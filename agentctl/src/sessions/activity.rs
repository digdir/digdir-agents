//! Harness activity: what a session's harness is doing, decided in one place from evidence.
//!
//! Every source that knows something about the harness (its hooks, its extension, a readiness
//! probe) states it as [`Evidence`], which names nothing harness- or terminal-specific.
//! [`Activity::applied`] is the only place the activity changes.

use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};

/// How long a prompt handed over at launch has to start its turn. A harness can drop it, such as
/// for a sign-in screen, and after this readiness counts as it does for a launch without one.
const LAUNCH_PROMPT_WINDOW: Duration = Duration::seconds(30);

/// What the harness is doing.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Phase {
    /// No launch has been recorded since the activity was created or cleared.
    #[default]
    Unknown,
    /// The harness was launched and cannot take input yet.
    Launching,
    /// The harness waits for input with no turn running.
    Ready,
    /// The harness is working on a turn.
    Working,
}

/// What a blocked harness waits for.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum BlockerKind {
    /// Approval of a call the harness wants to make.
    Permission,
    /// An answer to a question the harness asked.
    Question,
}

/// The operator decision a harness is blocked on.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Blocker {
    /// What it waits for.
    pub kind: BlockerKind,
    /// The harness's own ID of the request, when it gives one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request: Option<String>,
    /// When the harness became blocked.
    #[serde(with = "time::serde::rfc3339")]
    pub since: OffsetDateTime,
}

/// How a turn ended.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub enum Outcome {
    /// The harness finished the turn. This says nothing about whether the task succeeded.
    Completed,
    /// The operator interrupted the turn.
    Interrupted,
    /// The turn ended on an error, such as a failed request to the model.
    Failed {
        /// The harness's description of the error, when it gives one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

/// The end of a turn.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct TurnEnd {
    /// The harness's own ID of the turn, when it gives one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    /// How it ended.
    pub outcome: Outcome,
    /// When it ended.
    #[serde(with = "time::serde::rfc3339")]
    pub ended_at: OffsetDateTime,
}

/// What a session's harness is doing, as decided from the evidence applied to it.
///
/// Shaped after the Agent Host Protocol's per-chat status, so a protocol-fed runtime can fill it by
/// mapping its events to [`Evidence`].
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Activity {
    /// What the harness is doing.
    #[serde(default)]
    pub phase: Phase,
    /// The operator decision the harness is blocked on, whatever its phase: a background task can
    /// ask after the turn ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<Blocker>,
    /// Turns ended in the running launch, whatever their outcome.
    #[serde(default)]
    pub turns: u64,
    /// The latest turn end in the running launch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn: Option<TurnEnd>,
    /// The harness's own ID of the turn in progress, when it gives one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_turn: Option<String>,
    /// The launch handed the harness a first prompt whose turn has not started yet, so the
    /// harness is not waiting for input even where its screen or its quiet say so.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub launch_prompt: bool,
    /// Counts every piece of evidence applied to the session, across launches, so a writer can
    /// apply what it concluded only if nothing changed since it looked.
    #[serde(default)]
    pub version: u64,
    /// When the harness last reported anything in the running launch.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    pub last_event_at: Option<OffsetDateTime>,
    /// When `phase` last changed. A repeated signal of the same phase, such as an idle
    /// notification while waiting for input, does not move it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "time::serde::rfc3339::option"
    )]
    pub phase_since: Option<OffsetDateTime>,
}

/// One thing known about a session's harness, from whatever source, before it is applied to its
/// [`Activity`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Evidence {
    /// A launch of the harness was recorded.
    Launched {
        /// Whether the launch handed the harness a first prompt.
        prompted: bool,
    },
    /// The harness is up and named its conversation.
    Started {
        /// The harness's own ID of the conversation, which a later launch resumes.
        conversation: String,
        /// Where the harness writes the conversation, when it says.
        transcript: Option<String>,
    },
    /// The harness's input loop is up: it can take a prompt.
    InputReady,
    /// The harness waits for input with no turn running.
    Waiting,
    /// A turn is in progress: input was submitted, or the calls the harness waited on resolved.
    Working {
        /// The harness's own ID of the turn, when it gives one.
        turn: Option<String>,
    },
    /// The harness ended a turn.
    TurnEnded {
        /// The harness's own ID of the turn, when it gives one.
        turn: Option<String>,
        /// How it ended.
        outcome: Outcome,
    },
    /// The harness is blocked on the operator.
    Blocked {
        /// What it waits for.
        kind: BlockerKind,
        /// The harness's own ID of the request, when it gives one.
        request: Option<String>,
    },
    /// The operator decision the harness was blocked on was made.
    Unblocked,
}

impl Activity {
    /// How long after `at` a prompt handed over at launch still has to start its turn. `None`
    /// when no such prompt is pending.
    pub(super) fn launch_prompt_window(&self, at: OffsetDateTime) -> Option<Duration> {
        let age = self.phase_since.map_or(Duration::ZERO, |since| at - since);
        (self.launch_prompt && age < LAUNCH_PROMPT_WINDOW).then(|| LAUNCH_PROMPT_WINDOW - age)
    }

    /// The activity after `evidence`, observed at `at`. Readiness that changes nothing is not
    /// applied at all, so it moves no version another writer concluded from.
    #[must_use]
    pub fn applied(mut self, evidence: &Evidence, at: OffsetDateTime) -> Self {
        // Readiness found after the first input arrived must not undo its turn, and a prompt the
        // launch handed over is input that has arrived, while its turn can still start.
        let awaits_input =
            matches!(self.phase, Phase::Unknown | Phase::Launching) && self.launch_prompt_window(at).is_none();
        if matches!(evidence, Evidence::InputReady) && !awaits_input {
            return self;
        }
        let version = self.version.saturating_add(1);
        let previous = self.phase;
        match evidence {
            Evidence::Launched { prompted } => {
                return Self {
                    phase: Phase::Launching,
                    launch_prompt: *prompted,
                    version,
                    phase_since: Some(at),
                    ..Self::default()
                };
            }
            Evidence::Started { .. } => {
                // A late or repeated start must not move a session back from what came after it.
                if self.phase == Phase::Unknown {
                    self.phase = Phase::Launching;
                }
            }
            Evidence::InputReady => {
                self.phase = Phase::Ready;
                self.launch_prompt = false;
            }
            // A harness waiting for input is not blocked, even when it never said that the
            // operator refused or dismissed what blocked it.
            Evidence::Waiting => {
                self.phase = Phase::Ready;
                self.open_turn = None;
                self.launch_prompt = false;
                self.blocked = None;
            }
            Evidence::Working { turn } => {
                if turn.is_some() {
                    self.open_turn.clone_from(turn);
                } else if self.phase != Phase::Working {
                    self.open_turn = None;
                }
                self.phase = Phase::Working;
                self.blocked = None;
                self.launch_prompt = false;
            }
            Evidence::TurnEnded { turn, outcome } => {
                self.phase = Phase::Ready;
                self.launch_prompt = false;
                self.turns = self.turns.saturating_add(1);
                self.last_turn = Some(TurnEnd {
                    turn: turn.clone().or_else(|| self.open_turn.take()),
                    outcome: outcome.clone(),
                    ended_at: at,
                });
                self.open_turn = None;
                self.blocked = None;
            }
            // A report that names no request, such as a notification of the dialog the harness just
            // asked through, adds nothing to the blocker already known.
            Evidence::Blocked { request: None, .. } if self.blocked.is_some() => {}
            Evidence::Blocked { kind, request } => {
                let since = match &self.blocked {
                    Some(blocker) if blocker.kind == *kind => blocker.since,
                    _ => at,
                };
                self.blocked = Some(Blocker {
                    kind: *kind,
                    request: request.clone(),
                    since,
                });
            }
            Evidence::Unblocked => self.blocked = None,
        }
        if self.phase != previous || self.phase_since.is_none() {
            self.phase_since = Some(at);
        }
        // Only the harness's own evidence says when it last reported.
        if !matches!(evidence, Evidence::InputReady) {
            self.last_event_at = Some(at);
        }
        self.version = version;
        self
    }

    /// The activity of a harness that is gone: nothing is known, and the version goes on.
    #[must_use]
    pub fn cleared(&self) -> Self {
        Self {
            version: self.version.saturating_add(1),
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use time::OffsetDateTime;

    use super::{Activity, Blocker, BlockerKind, Evidence, Outcome, Phase, TurnEnd};

    fn at(seconds: i64) -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(seconds).expect("timestamp")
    }

    fn started() -> Evidence {
        Evidence::Started {
            conversation: "native".into(),
            transcript: None,
        }
    }

    fn working(turn: &str) -> Evidence {
        Evidence::Working {
            turn: Some(turn.into()),
        }
    }

    fn ended(turn: Option<&str>, outcome: Outcome) -> Evidence {
        Evidence::TurnEnded {
            turn: turn.map(str::to_owned),
            outcome,
        }
    }

    fn blocked(kind: BlockerKind, request: Option<&str>) -> Evidence {
        Evidence::Blocked {
            kind,
            request: request.map(str::to_owned),
        }
    }

    /// Applies `evidence` in order, one second apart from `at(1)`.
    fn apply(activity: Activity, evidence: &[Evidence]) -> Activity {
        evidence.iter().zip(1..).fold(activity, |activity, (evidence, second)| {
            activity.applied(evidence, at(second))
        })
    }

    #[test]
    fn a_launch_starts_over_and_keeps_counting_versions() {
        let before = apply(
            Activity::default(),
            &[Evidence::Launched { prompted: false }, started(), working("a")],
        );
        let relaunched = before.clone().applied(&Evidence::Launched { prompted: false }, at(10));
        assert_eq!(
            relaunched,
            Activity {
                phase: Phase::Launching,
                version: before.version + 1,
                phase_since: Some(at(10)),
                ..Activity::default()
            }
        );
        assert_eq!(
            before.cleared(),
            Activity {
                version: before.version + 1,
                ..Activity::default()
            }
        );
    }

    #[test]
    fn a_start_alone_does_not_make_a_session_ready_or_working() {
        let launched = apply(
            Activity::default(),
            &[Evidence::Launched { prompted: false }, started()],
        );
        assert_eq!(launched.phase, Phase::Launching);
        assert_eq!(launched.last_event_at, Some(at(2)));
        assert_eq!(launched.phase_since, Some(at(1)), "the start did not change the phase");

        let unknown = Activity::default().applied(&started(), at(1));
        assert_eq!(
            unknown.phase,
            Phase::Launching,
            "a row from before launches were recorded"
        );
    }

    #[test]
    fn a_prompt_handed_over_at_launch_has_a_window_to_start_its_turn() {
        let launched = Activity::default().applied(&Evidence::Launched { prompted: true }, at(0));
        let early = launched.clone().applied(&Evidence::InputReady, at(29));
        assert_eq!(early, launched, "the prompt's turn can still start");
        let late = launched.applied(&Evidence::InputReady, at(30));
        assert_eq!((late.phase, late.launch_prompt), (Phase::Ready, false));
    }

    #[test]
    fn readiness_found_by_agentd_is_not_a_report() {
        let launched = apply(Activity::default(), &[Evidence::Launched { prompted: false }]);
        assert_eq!(launched.last_event_at, None);
        let ready = launched.clone().applied(&Evidence::InputReady, at(5));
        assert_eq!((ready.phase, ready.last_event_at), (Phase::Ready, None));
        assert_eq!(ready.version, launched.version + 1);
        assert_eq!(ready.phase_since, Some(at(5)));
    }

    #[test]
    fn late_starts_and_readiness_do_not_move_a_session_back() {
        let working = apply(
            Activity::default(),
            &[Evidence::Launched { prompted: false }, working("a")],
        );
        let after = working.clone().applied(&started(), at(5));
        assert_eq!((after.phase, after.open_turn.as_deref()), (Phase::Working, Some("a")));
        assert_eq!(after.version, working.version + 1, "it was still applied");
        assert_eq!(
            working.clone().applied(&Evidence::InputReady, at(5)),
            working,
            "readiness that changes nothing is not applied"
        );
        let ready = apply(
            Activity::default(),
            &[Evidence::Launched { prompted: false }, Evidence::Waiting],
        );
        assert_eq!(ready.applied(&started(), at(5)).phase, Phase::Ready);
    }

    /// A harness started with a prompt shows its input box, and goes quiet, before its turn starts.
    #[test]
    fn a_launch_with_a_prompt_is_not_ready_before_its_turn() {
        let prompted = apply(
            Activity::default(),
            &[Evidence::Launched { prompted: true }, started(), Evidence::InputReady],
        );
        assert_eq!(prompted.phase, Phase::Launching);
        assert!(prompted.launch_prompt);
        let working = prompted.applied(&working("a"), at(9));
        assert_eq!((working.phase, working.launch_prompt), (Phase::Working, false));
        let ended = apply(
            Activity::default(),
            &[
                Evidence::Launched { prompted: true },
                ended(None, Outcome::Completed),
                Evidence::InputReady,
            ],
        );
        assert_eq!((ended.phase, ended.launch_prompt), (Phase::Ready, false));
    }

    #[test]
    fn readiness_moves_only_a_launching_session() {
        for (before, after) in [
            (Phase::Unknown, Phase::Ready),
            (Phase::Launching, Phase::Ready),
            (Phase::Ready, Phase::Ready),
            (Phase::Working, Phase::Working),
        ] {
            let activity = Activity {
                phase: before,
                ..Activity::default()
            };
            assert_eq!(
                activity.applied(&Evidence::InputReady, at(1)).phase,
                after,
                "from {before:?}"
            );
        }
    }

    #[test]
    fn a_turn_end_records_its_outcome_and_turn() {
        let activity = apply(
            Activity::default(),
            &[
                Evidence::Launched { prompted: false },
                Evidence::InputReady,
                working("a"),
                blocked(BlockerKind::Permission, Some("call")),
                ended(None, Outcome::Interrupted),
            ],
        );
        assert_eq!(activity.phase, Phase::Ready);
        assert_eq!(activity.turns, 1);
        assert_eq!(activity.open_turn, None);
        assert_eq!(activity.blocked, None);
        assert_eq!(
            activity.last_turn,
            Some(TurnEnd {
                turn: Some("a".into()),
                outcome: Outcome::Interrupted,
                ended_at: at(5),
            }),
            "an end without an ID ends the open turn"
        );

        let failed = activity.applied(
            &ended(
                Some("b"),
                Outcome::Failed {
                    message: Some("rate limited".into()),
                },
            ),
            at(9),
        );
        assert_eq!(failed.turns, 2, "every outcome counts as a turn end");
        assert_eq!(failed.last_turn.and_then(|end| end.turn).as_deref(), Some("b"));
    }

    #[test]
    fn work_without_a_turn_id_keeps_the_open_turn_only_within_a_turn() {
        let continued = apply(
            Activity::default(),
            &[
                Evidence::Launched { prompted: false },
                working("a"),
                Evidence::Working { turn: None },
            ],
        );
        assert_eq!(continued.open_turn.as_deref(), Some("a"));

        let new_turn = apply(
            Activity::default(),
            &[
                Evidence::Launched { prompted: false },
                working("a"),
                Evidence::Waiting,
                Evidence::Working { turn: None },
            ],
        );
        assert_eq!(new_turn.open_turn, None);
    }

    #[test]
    fn blocking_is_independent_of_the_phase() {
        let asked = apply(
            Activity::default(),
            &[
                Evidence::Launched { prompted: false },
                working("a"),
                blocked(BlockerKind::Permission, Some("call")),
            ],
        );
        assert_eq!(asked.phase, Phase::Working);
        assert_eq!(
            asked.blocked,
            Some(Blocker {
                kind: BlockerKind::Permission,
                request: Some("call".into()),
                since: at(3),
            })
        );
        // A harness can report one dialog twice: as the request, then as a notification that
        // names neither the request nor that it is a question.
        let notified = asked.clone().applied(&blocked(BlockerKind::Question, None), at(4));
        assert_eq!(
            notified.blocked, asked.blocked,
            "a report without a request adds nothing"
        );
        let idle = notified.clone().applied(&Evidence::Waiting, at(5));
        assert_eq!(
            (idle.phase, idle.blocked),
            (Phase::Ready, None),
            "a harness can wait for input after a refusal it did not report"
        );
        let again = notified.applied(&blocked(BlockerKind::Permission, Some("call")), at(5));
        assert_eq!(again.blocked, asked.blocked, "the same request keeps its start");
        let question = again.applied(&blocked(BlockerKind::Question, Some("ask")), at(6));
        assert_eq!(question.blocked.as_ref().map(|blocker| blocker.since), Some(at(6)));
        assert_eq!(
            question.blocked.as_ref().and_then(|blocker| blocker.request.as_deref()),
            Some("ask")
        );

        let answered = question.applied(&Evidence::Unblocked, at(6));
        assert_eq!((answered.phase, answered.blocked), (Phase::Working, None));

        let after_turn = apply(
            Activity::default(),
            &[
                Evidence::Launched { prompted: false },
                Evidence::Waiting,
                blocked(BlockerKind::Question, None),
            ],
        );
        assert_eq!(
            after_turn.phase,
            Phase::Ready,
            "a background task can ask after the turn"
        );
        assert!(after_turn.blocked.is_some());
        let resumed = after_turn.applied(&working("b"), at(9));
        assert_eq!(resumed.blocked, None, "a new turn clears what blocked the last");
    }

    #[test]
    fn the_phase_keeps_its_start_time_through_repeated_signals() {
        let waiting = apply(
            Activity::default(),
            &[
                Evidence::Launched { prompted: false },
                working("a"),
                ended(None, Outcome::Completed),
            ],
        );
        assert_eq!(waiting.phase_since, Some(at(3)));
        let notified = waiting.applied(&Evidence::Waiting, at(70));
        assert_eq!(
            notified.phase_since,
            Some(at(3)),
            "an idle notification does not restart the wait"
        );
        assert_eq!(notified.last_event_at, Some(at(70)));
        assert_eq!(notified.applied(&working("b"), at(80)).phase_since, Some(at(80)));
    }

    #[test]
    fn every_piece_of_evidence_counts_a_version() {
        let evidence = [
            Evidence::Launched { prompted: false },
            started(),
            Evidence::InputReady,
            working("a"),
            blocked(BlockerKind::Permission, None),
            Evidence::Unblocked,
            ended(Some("a"), Outcome::Completed),
            Evidence::Waiting,
        ];
        let activity = apply(Activity::default(), &evidence);
        assert_eq!(activity.version, 8);
    }

    #[test]
    fn turn_count_and_version_saturate() {
        let activity = Activity {
            turns: u64::MAX,
            version: u64::MAX,
            ..Activity::default()
        };
        let ended = activity.applied(&ended(None, Outcome::Completed), at(1));
        assert_eq!((ended.turns, ended.version), (u64::MAX, u64::MAX));
    }

    #[test]
    fn stored_activity_round_trips_and_older_rows_decode() {
        let activity = apply(
            Activity::default(),
            &[
                Evidence::Launched { prompted: false },
                working("a"),
                blocked(BlockerKind::Question, Some("q")),
                ended(
                    Some("a"),
                    Outcome::Failed {
                        message: Some("boom".into()),
                    },
                ),
            ],
        );
        let json = serde_json::to_value(&activity).expect("encode");
        assert_eq!(
            json["lastTurn"]["outcome"],
            serde_json::json!({ "kind": "failed", "message": "boom" })
        );
        assert_eq!(serde_json::from_value::<Activity>(json).expect("decode"), activity);

        let older: Activity = serde_json::from_str(
            r#"{"phase":"working","turns":2,"lastEventAt":"2026-12-01T10:00:00Z","phaseSince":"2026-12-01T09:59:00Z"}"#,
        )
        .expect("a row written before the model grew decodes");
        assert_eq!((older.phase, older.turns, older.version), (Phase::Working, 2, 0));
    }
}
