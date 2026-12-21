//! Session persistence with one column group per write owner.

use rusqlite::{Connection, OptionalExtension as _, params};
use serde::{Deserialize, Serialize};

use crate::{
    AgentId, Error, Harness,
    sessions::{
        Activity, Applied, Evidence, Guard, LaunchState, LaunchToken, Lifecycle, LifecycleState, NewSession, Reported,
        Session, SessionId, SessionName, Status,
    },
};

use super::{agents, database_error};

const SESSION_COLUMNS: &str = "sessions.id, sessions.agent_id, agents.active_name, sessions.name, \
    sessions.harness, sessions.created_at, sessions.activation_generation, sessions.lifecycle_json, \
    sessions.harness_native_id, sessions.harness_transcript_path, sessions.activity_json, \
    sessions.model, sessions.effort, sessions.deletion_timestamp, sessions.archived_at";

/// Reconciler-owned column: the lifecycle half of the status plus the
/// activation revision it was observed at.
#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct LifecycleRow {
    #[serde(default)]
    state: LifecycleState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failure: Option<String>,
    #[serde(default)]
    observed_activation_generation: u64,
    /// When `state` last changed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    since: Option<time::OffsetDateTime>,
}

pub(super) fn ensure(
    connection: &mut Connection,
    agent: &str,
    name: &SessionName,
    new: &NewSession,
) -> Result<Session, Error> {
    let transaction = connection.transaction().map_err(database_error)?;
    let owner = agents::get_by_name(&transaction, agent)?;
    if owner.agent.metadata.deletion_timestamp.is_some() {
        return Err(Error::Conflict);
    }
    let agent_id = owner.id;
    if let Some(session) = query_named(&transaction, agent_id, name)? {
        // The name is free again only once the reconciler has released the
        // harness and removed the row, so recreating it now would revive a
        // session that is already going away.
        if session.is_deleting() {
            return Err(Error::Invalid(format!(
                "Session \"{name}\" is being deleted; its name is free once its harness has stopped"
            )));
        }
        // Two callers may both find no session and both resolve one; the first
        // recorded selections bind, so a loser that explicitly chose differently
        // learns about it, while one that chose nothing gets the session as is.
        if session.harness != new.harness {
            return Err(Error::Invalid(format!(
                "Session \"{name}\" already uses harness {:?}, not {:?}",
                session.harness.as_str(),
                new.harness.as_str()
            )));
        }
        if let Some(conflict) = session.model_selection.conflict_with(&new.requested) {
            return Err(Error::Invalid(format!("Session \"{name}\" {conflict}")));
        }
        transaction.commit().map_err(database_error)?;
        return Ok(session);
    }
    let id = SessionId::generate();
    let created_at = time::OffsetDateTime::now_utc().unix_timestamp();
    transaction
        .execute(
            "INSERT INTO sessions (id, agent_id, name, harness, created_at, initial_prompt, model, effort) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                id.to_string(),
                agent_id.to_string(),
                name.as_str(),
                new.harness.as_str(),
                created_at,
                new.initial_prompt.as_deref(),
                new.model_selection.model_str(),
                new.model_selection.effort_str(),
            ],
        )
        .map_err(database_error)?;
    let session = query_named(&transaction, agent_id, name)?.ok_or(Error::NotFound)?;
    transaction.commit().map_err(database_error)?;
    Ok(session)
}

pub(super) fn get(connection: &Connection, id: SessionId) -> Result<Session, Error> {
    connection
        .query_row(
            &format!(
                "SELECT {SESSION_COLUMNS} FROM sessions JOIN agents ON agents.id = sessions.agent_id \
                 WHERE sessions.id = ?1 AND agents.active_name IS NOT NULL"
            ),
            [id.to_string()],
            decode_row,
        )
        .optional()
        .map_err(database_error)?
        .ok_or(Error::NotFound)
}

pub(super) fn get_by_name(connection: &Connection, agent: &str, name: &SessionName) -> Result<Session, Error> {
    let owner = agents::get_by_name(connection, agent)?;
    query_named(connection, owner.id, name)?.ok_or(Error::NotFound)
}

pub(super) fn list_all(connection: &Connection) -> Result<Vec<Session>, Error> {
    query_many(
        connection,
        &format!(
            "SELECT {SESSION_COLUMNS} FROM sessions JOIN agents ON agents.id = sessions.agent_id \
             WHERE agents.active_name IS NOT NULL ORDER BY agents.active_name, sessions.name"
        ),
        [],
    )
}

pub(super) fn list_for_agent(connection: &Connection, agent: &str) -> Result<Vec<Session>, Error> {
    query_many(
        connection,
        &format!(
            "SELECT {SESSION_COLUMNS} FROM sessions JOIN agents ON agents.id = sessions.agent_id \
             WHERE agents.active_name = ?1 ORDER BY sessions.name"
        ),
        [agent],
    )
}

pub(super) fn activate(connection: &Connection, id: SessionId) -> Result<u64, Error> {
    let changed = connection
        .execute(
            "UPDATE sessions SET activation_generation = activation_generation + 1 WHERE id = ?1",
            [id.to_string()],
        )
        .map_err(database_error)?;
    if changed != 1 {
        return Err(Error::NotFound);
    }
    connection
        .query_row(
            "SELECT activation_generation FROM sessions WHERE id = ?1",
            [id.to_string()],
            |row| {
                let generation = row.get::<_, i64>(0)?;
                u64::try_from(generation).map_err(conversion_error)
            },
        )
        .map_err(database_error)
}

/// Records the first release request for one named session; repeating it
/// returns the session already marked.
pub(super) fn mark_deleting(connection: &mut Connection, agent: &str, name: &SessionName) -> Result<Session, Error> {
    let transaction = connection.transaction().map_err(database_error)?;
    let owner = agents::get_by_name(&transaction, agent)?;
    let mut session = query_named(&transaction, owner.id, name)?.ok_or(Error::NotFound)?;
    if !session.is_deleting() {
        let changed = transaction
            .execute(
                "UPDATE sessions SET deletion_timestamp = ?1 WHERE id = ?2 AND deletion_timestamp IS NULL",
                params![time::OffsetDateTime::now_utc().unix_timestamp(), session.id.to_string()],
            )
            .map_err(database_error)?;
        if changed != 1 {
            return Err(Error::Conflict);
        }
        // Read the marker back so callers see the stored second, not a
        // higher-precision value this session would never report again.
        session = query_named(&transaction, owner.id, name)?.ok_or(Error::NotFound)?;
    }
    transaction.commit().map_err(database_error)?;
    Ok(session)
}

/// Records whether one named session is archived. Archiving an archived
/// session keeps its original time; unarchiving clears it.
pub(super) fn set_archived(
    connection: &mut Connection,
    agent: &str,
    name: &SessionName,
    archived: bool,
) -> Result<Session, Error> {
    let transaction = connection.transaction().map_err(database_error)?;
    let owner = agents::get_by_name(&transaction, agent)?;
    let session = query_named(&transaction, owner.id, name)?.ok_or(Error::NotFound)?;
    if session.is_deleting() {
        return Err(Error::NotFound);
    }
    if session.is_archived() != archived {
        let archived_at = archived.then(|| time::OffsetDateTime::now_utc().unix_timestamp());
        transaction
            .execute(
                "UPDATE sessions SET archived_at = ?1 WHERE id = ?2",
                params![archived_at, session.id.to_string()],
            )
            .map_err(database_error)?;
    }
    let session = query_named(&transaction, owner.id, name)?.ok_or(Error::NotFound)?;
    transaction.commit().map_err(database_error)?;
    Ok(session)
}

/// Removes a released session. Rows keyed to it, such as its activity reports,
/// cascade with it.
pub(super) fn finalize_deletion(connection: &Connection, id: SessionId) -> Result<(), Error> {
    let changed = connection
        .execute(
            "DELETE FROM sessions WHERE id = ?1 AND deletion_timestamp IS NOT NULL",
            [id.to_string()],
        )
        .map_err(database_error)?;
    if changed == 1 { Ok(()) } else { Err(Error::Conflict) }
}

pub(super) fn update_lifecycle(
    connection: &Connection,
    id: SessionId,
    lifecycle: Lifecycle,
    observed_activation_generation: u64,
) -> Result<(), Error> {
    let current = connection
        .query_row(
            "SELECT lifecycle_json FROM sessions WHERE id = ?1",
            params![id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(database_error)?
        .ok_or(Error::NotFound)?;
    let current = serde_json::from_str::<LifecycleRow>(&current)?;
    let since = if current.state == lifecycle.state {
        current.since
    } else {
        Some(time::OffsetDateTime::now_utc())
    };
    let row = LifecycleRow {
        state: lifecycle.state,
        failure: lifecycle.failure,
        observed_activation_generation,
        since,
    };
    let changed = connection
        .execute(
            "UPDATE sessions SET lifecycle_json = ?1 WHERE id = ?2",
            params![serde_json::to_string(&row)?, id.to_string()],
        )
        .map_err(database_error)?;
    if changed == 1 { Ok(()) } else { Err(Error::NotFound) }
}

/// Clears every reported column: the previous harness incarnation's conversation no longer
/// exists, so neither do its ID, transcript or activity. The activity's version goes on.
pub(super) fn clear_report(connection: &mut Connection, id: SessionId) -> Result<(), Error> {
    let transaction = connection.transaction().map_err(database_error)?;
    let activity = current_activity(&transaction, id)?.ok_or(Error::NotFound)?;
    transaction
        .execute(
            "UPDATE sessions SET harness_native_id = NULL, harness_transcript_path = NULL, activity_json = ?1 \
             WHERE id = ?2",
            params![serde_json::to_string(&activity.cleared())?, id.to_string()],
        )
        .map_err(database_error)?;
    transaction.commit().map_err(database_error)
}

/// The harness of the session's current launch, when `token` identifies it and its agent is active.
pub(super) fn launch_harness(connection: &Connection, id: SessionId, token: &LaunchToken) -> Result<Harness, Error> {
    connection
        .query_row(
            &format!("SELECT sessions.harness FROM sessions WHERE {CURRENT_LAUNCH}"),
            params![id.to_string(), token.expose()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(database_error)?
        .ok_or(Error::NotFound)?
        .parse()
        .map_err(|error| Error::Database(format!("invalid session harness: {error}")))
}

/// Rows of the session `?1` whose current launch has token `?2`, of an active agent.
const CURRENT_LAUNCH: &str = "sessions.id = ?1 AND sessions.launch_token = ?2 \
    AND EXISTS ( \
        SELECT 1 FROM agents \
        WHERE agents.id = sessions.agent_id AND agents.active_name IS NOT NULL \
    )";

/// Applies one piece of evidence to the session's activity, when `guard` lets it.
///
/// A launch's report applies only while its token identifies the current launch of an active
/// agent, otherwise `Error::NotFound`. Its event ID is claimed in the same transaction, so a
/// repeated report is a [`Applied::Duplicate`]. A version guard applies only while the activity is
/// still at that version, otherwise [`Applied::Conflict`]. A start also records the conversation's
/// ID and transcript location.
pub(super) fn apply_evidence(
    connection: &mut Connection,
    id: SessionId,
    guard: &Guard,
    evidence: &Evidence,
    at: time::OffsetDateTime,
) -> Result<Applied, Error> {
    let transaction = connection.transaction().map_err(database_error)?;
    let activity = match guard {
        Guard::Launch { token, event_id } => {
            let current = transaction
                .query_row(
                    &format!("SELECT sessions.activity_json FROM sessions WHERE {CURRENT_LAUNCH}"),
                    params![id.to_string(), token.expose()],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(database_error)?
                .ok_or(Error::NotFound)?;
            let claimed = transaction
                .execute(
                    "INSERT INTO session_activity_reports (session_id, launch_token, event_id) VALUES (?1, ?2, ?3) \
                     ON CONFLICT (session_id, launch_token, event_id) DO NOTHING",
                    params![id.to_string(), token.expose(), event_id.to_string()],
                )
                .map_err(database_error)?;
            if claimed == 0 {
                return Ok(Applied::Duplicate);
            }
            serde_json::from_str::<Activity>(&current)?
        }
        Guard::Version(version) => {
            let activity = current_activity(&transaction, id)?.ok_or(Error::NotFound)?;
            if activity.version != *version {
                return Ok(Applied::Conflict);
            }
            activity
        }
    };
    if let Evidence::Started {
        conversation,
        transcript,
    } = evidence
    {
        transaction
            .execute(
                "UPDATE sessions SET harness_native_id = ?1, harness_transcript_path = ?2 WHERE id = ?3",
                params![conversation, transcript, id.to_string()],
            )
            .map_err(database_error)?;
    }
    let activity = activity.applied(evidence, at);
    write_activity(&transaction, id, &activity)?;
    transaction.commit().map_err(database_error)?;
    Ok(Applied::Applied(activity))
}

fn current_activity(connection: &Connection, id: SessionId) -> Result<Option<Activity>, Error> {
    connection
        .query_row(
            "SELECT activity_json FROM sessions WHERE id = ?1",
            [id.to_string()],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(database_error)?
        .map(|json| serde_json::from_str(&json).map_err(Error::from))
        .transpose()
}

fn write_activity(connection: &Connection, id: SessionId, activity: &Activity) -> Result<(), Error> {
    connection
        .execute(
            "UPDATE sessions SET activity_json = ?1 WHERE id = ?2",
            params![serde_json::to_string(activity)?, id.to_string()],
        )
        .map_err(database_error)?;
    Ok(())
}

pub(super) fn record_launch(
    connection: &mut Connection,
    id: SessionId,
    token: &LaunchToken,
    sandbox: &str,
    launched_at: i64,
    attempts: u32,
) -> Result<Option<String>, Error> {
    let transaction = connection.transaction().map_err(database_error)?;
    let (prompt, activity): (Option<String>, String) = transaction
        .query_row(
            "SELECT initial_prompt, activity_json FROM sessions WHERE id = ?1",
            [id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(database_error)?
        .ok_or(Error::NotFound)?;
    let launched = time::OffsetDateTime::from_unix_timestamp(launched_at)
        .map_err(|error| Error::Database(format!("invalid launch time: {error}")))?;
    let activity = serde_json::from_str::<Activity>(&activity)?.applied(
        &Evidence::Launched {
            prompted: prompt.as_deref().is_some_and(|prompt| !prompt.trim().is_empty()),
        },
        launched,
    );
    transaction
        .execute(
            "UPDATE sessions SET launch_token = ?1, launch_sandbox = ?2, launched_at = ?3, launch_attempts = ?4, \
             activity_json = ?5, initial_prompt = NULL WHERE id = ?6",
            params![
                token.expose(),
                sandbox,
                launched_at,
                attempts,
                serde_json::to_string(&activity)?,
                id.to_string()
            ],
        )
        .map_err(database_error)?;
    // Reports from previous launches can no longer authenticate, so their IDs can be discarded.
    transaction
        .execute(
            "DELETE FROM session_activity_reports WHERE session_id = ?1",
            [id.to_string()],
        )
        .map_err(database_error)?;
    transaction.commit().map_err(database_error)?;
    Ok(prompt)
}

pub(super) fn launch_state(connection: &Connection, id: SessionId) -> Result<Option<LaunchState>, Error> {
    connection
        .query_row(
            "SELECT launch_token, launch_sandbox, launched_at, launch_attempts
             FROM sessions WHERE id = ?1",
            [id.to_string()],
            |row| {
                let token = row
                    .get::<_, Option<String>>(0)?
                    .map(|token| token.parse().map_err(conversion_error))
                    .transpose()?;
                let sandbox = row.get::<_, Option<String>>(1)?;
                let launched_at = row.get::<_, Option<i64>>(2)?;
                let attempts = row.get::<_, u32>(3)?;
                let (Some(token), Some(sandbox), Some(launched_at)) = (token, sandbox, launched_at) else {
                    return Ok(None);
                };
                Ok(Some(LaunchState {
                    token,
                    sandbox,
                    launched_at,
                    attempts,
                }))
            },
        )
        .optional()
        .map_err(database_error)?
        .ok_or(Error::NotFound)
}

pub(super) fn reset_launch_attempts(connection: &Connection, id: SessionId) -> Result<(), Error> {
    let changed = connection
        .execute(
            "UPDATE sessions SET launch_attempts = 0 WHERE id = ?1",
            [id.to_string()],
        )
        .map_err(database_error)?;
    if changed == 1 { Ok(()) } else { Err(Error::NotFound) }
}

fn query_named(connection: &Connection, agent: AgentId, name: &SessionName) -> Result<Option<Session>, Error> {
    connection
        .query_row(
            &format!(
                "SELECT {SESSION_COLUMNS} FROM sessions JOIN agents ON agents.id = sessions.agent_id \
                 WHERE sessions.agent_id = ?1 AND sessions.name = ?2 AND agents.active_name IS NOT NULL"
            ),
            params![agent.to_string(), name.as_str()],
            decode_row,
        )
        .optional()
        .map_err(database_error)
}

fn query_many<P>(connection: &Connection, sql: &str, params: P) -> Result<Vec<Session>, Error>
where
    P: rusqlite::Params,
{
    let mut statement = connection.prepare(sql).map_err(database_error)?;
    statement
        .query_map(params, decode_row)
        .map_err(database_error)?
        .map(|row| row.map_err(database_error))
        .collect()
}

fn decode_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Session> {
    let id = row.get::<_, String>(0)?.parse().map_err(conversion_error)?;
    let agent_id = row.get::<_, String>(1)?.parse().map_err(conversion_error)?;
    let agent = row.get::<_, String>(2)?;
    let name = SessionName::new(row.get::<_, String>(3)?).map_err(conversion_error)?;
    let harness = row.get::<_, String>(4)?.parse().map_err(conversion_error)?;
    let created_at = time::OffsetDateTime::from_unix_timestamp(row.get::<_, i64>(5)?).map_err(conversion_error)?;
    let activation_generation = u64::try_from(row.get::<_, i64>(6)?).map_err(conversion_error)?;
    let lifecycle = serde_json::from_str::<LifecycleRow>(&row.get::<_, String>(7)?).map_err(conversion_error)?;
    let harness_session_id = row.get::<_, Option<String>>(8)?;
    let harness_transcript_path = row.get::<_, Option<String>>(9)?;
    let activity = serde_json::from_str::<Activity>(&row.get::<_, String>(10)?).map_err(conversion_error)?;
    let model = row
        .get::<_, Option<String>>(11)?
        .map(crate::Model::new)
        .transpose()
        .map_err(conversion_error)?;
    let effort = row
        .get::<_, Option<String>>(12)?
        .map(crate::Effort::new)
        .transpose()
        .map_err(conversion_error)?;
    let deletion_timestamp = row
        .get::<_, Option<i64>>(13)?
        .map(time::OffsetDateTime::from_unix_timestamp)
        .transpose()
        .map_err(conversion_error)?;
    let archived_at = row
        .get::<_, Option<i64>>(14)?
        .map(time::OffsetDateTime::from_unix_timestamp)
        .transpose()
        .map_err(conversion_error)?;
    Ok(Session {
        id,
        agent_id,
        agent,
        name,
        harness,
        model_selection: crate::ModelSelection { model, effort },
        created_at,
        deletion_timestamp,
        archived_at,
        status: Status::observed(
            Lifecycle {
                state: lifecycle.state,
                failure: lifecycle.failure,
            },
            Reported {
                harness_session_id,
                harness_transcript_path,
                activity,
            },
            lifecycle.since,
            archived_at,
        ),
        activation_generation,
        observed_activation_generation: lifecycle.observed_activation_generation,
    })
}

fn conversion_error(error: impl std::error::Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(error))
}
