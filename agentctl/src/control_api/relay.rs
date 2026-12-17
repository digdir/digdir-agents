//! Relays a stream between agentd and the client whose call opened it: a program's terminal or execution as frames,
//! or a connection to a guest's port as bytes.

use std::{rc::Rc, time::Duration};

use bytes::{Bytes, BytesMut};
use futures_util::StreamExt as _;
use sandbox::{
    LocalFuture,
    execution::{ExecutionEvent, ExecutionEventStream, ExecutionInput},
    terminal::{TerminalControl, TerminalEvent, TerminalEventStream, TerminalSize},
};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader, WriteHalf},
    time::Instant,
};

use crate::{Error, sign_in::Shown};

use super::{
    frames::{AGENTD_STOPPING, Ended, Frame, FrameReader, write_frame},
    server::Server,
};

/// How long a program has to exit after it is asked to, before it is killed. tmux's client detaches at once on
/// `SIGTERM`, so this only matters for a program that ignores it, such as an interactive shell.
pub(super) const DETACH_GRACE: Duration = Duration::from_secs(2);

/// What a call opened for its client, which its connection carries from the response on.
pub enum Stream {
    /// A program, as frames.
    Program(Program),
    /// A connection to a port in an agent's guest, as bytes.
    Bytes(Box<dyn GuestBytes>),
}

/// A program `agentd` started for a client, in a terminal or not, and how to stop it.
pub struct Program {
    io: ProgramIo,
    events: ProgramEvents,
    process: Box<dyn ProgramProcess>,
}

type ProgramEvents = std::pin::Pin<Box<dyn futures_util::Stream<Item = Result<ProgramEvent, sandbox::Error>>>>;

/// What a client can send a program besides closing: a terminal's input and size, or an execution's standard input.
enum ProgramIo {
    Terminal(Rc<dyn TerminalControl>),
    /// `None` when the client asked for no input, as the program then reads none.
    Execution(Option<Rc<dyn ExecutionInput>>),
}

/// One thing a program did, whatever runs it.
enum ProgramEvent {
    /// What a terminal shows, or standard output.
    Output(Bytes),
    /// Standard error, which a terminal mixes into its output.
    ErrorOutput(Bytes),
    Exited(i32),
    Failed(String),
    /// The stream ends for this reason, which the program's exit led to.
    Ended(Ended),
    /// Nothing a client needs, such as that the program started.
    Other,
}

impl Program {
    /// A program in a terminal: `control` takes the client's input and size, `events` are what it draws and how it
    /// ends, and `process` stops it. Dropping `process` releases what the terminal held.
    #[must_use]
    pub fn terminal(
        control: Rc<dyn TerminalControl>,
        events: TerminalEventStream,
        process: Box<dyn ProgramProcess>,
    ) -> Self {
        Self {
            io: ProgramIo::Terminal(control),
            events: Box::pin(events.map(|event| {
                event.map(|event| match event {
                    TerminalEvent::Output(bytes) => ProgramEvent::Output(bytes),
                    TerminalEvent::Exited(status) => ProgramEvent::Exited(status.code),
                    TerminalEvent::Failed { message } => ProgramEvent::Failed(message),
                    _ => ProgramEvent::Other,
                })
            })),
            process,
        }
    }

    /// A program without a terminal: `input` takes the client's standard input when it asked for it, `events` are
    /// its standard output and error and how it ends, and `process` stops it.
    #[must_use]
    pub fn execution(
        input: Option<Rc<dyn ExecutionInput>>,
        events: ExecutionEventStream,
        process: Box<dyn ProgramProcess>,
    ) -> Self {
        Self {
            io: ProgramIo::Execution(input),
            events: Box::pin(events.map(|event| {
                event.map(|event| match event {
                    ExecutionEvent::Stdout(bytes) => ProgramEvent::Output(bytes),
                    ExecutionEvent::Stderr(bytes) => ProgramEvent::ErrorOutput(bytes),
                    ExecutionEvent::Exited(status) => ProgramEvent::Exited(status.code),
                    ExecutionEvent::Failed { message } => ProgramEvent::Failed(message),
                    _ => ProgramEvent::Other,
                })
            })),
            process,
        }
    }
}

/// What a program `agentd` runs itself, rather than in a sandbox, does next.
pub enum OwnEvent {
    /// What its terminal shows.
    Output(Bytes),
    /// Its stream ends for this reason.
    Ended(Ended),
}

impl Program {
    /// A program `agentd` runs itself, in a terminal: `control` takes the client's input and size, `events` are what
    /// it shows and how its stream ends, and `process` stops it. Once `process` has asked it to stop, it still ends with
    /// [`OwnEvent::Ended`].
    #[must_use]
    pub fn own(
        control: Rc<dyn TerminalControl>,
        events: std::pin::Pin<Box<dyn futures_util::Stream<Item = OwnEvent>>>,
        process: Box<dyn ProgramProcess>,
    ) -> Self {
        Self {
            io: ProgramIo::Terminal(control),
            events: Box::pin(events.map(|event| {
                Ok(match event {
                    OwnEvent::Output(bytes) => ProgramEvent::Output(bytes),
                    OwnEvent::Ended(ended) => ProgramEvent::Ended(ended),
                })
            })),
            process,
        }
    }

    /// This program, but once it exits with 0, its stream ends with what `finish` makes of what it showed, as `shown`
    /// keeps it, instead of with its exit. A sign-in ends that way, with what agentd kept, as the client may not hold
    /// its credential.
    ///
    /// `finish` runs to its end even when the relay stops waiting for it, such as once the client has gone, so that a
    /// credential the program signed in to is not lost halfway through being kept.
    #[must_use]
    pub fn finishing<F>(self, shown: Shown, finish: F) -> Self
    where
        F: FnOnce(Shown) -> LocalFuture<'static, Ended> + 'static,
    {
        let Self { io, events, process } = self;
        let events = futures_util::stream::unfold(
            (events, Some(shown), Some(finish)),
            |(mut events, mut shown, mut finish)| async move {
                let event = match events.next().await? {
                    Ok(ProgramEvent::Output(bytes)) => {
                        if let Some(shown) = &mut shown {
                            shown.push(&bytes);
                        }
                        Ok(ProgramEvent::Output(bytes))
                    }
                    Ok(ProgramEvent::Exited(0))
                        if let Some(finish) = finish.take()
                            && let Some(shown) = shown.take() =>
                    {
                        let finished = tokio::task::spawn_local(finish(shown)).await;
                        Ok(ProgramEvent::Ended(finished.unwrap_or_else(|error| {
                            Ended::NotKept(format!("agentd could not finish: {error}"))
                        })))
                    }
                    event => event,
                };
                Some((event, (events, shown, finish)))
            },
        );
        Self {
            io,
            events: Box::pin(events),
            process,
        }
    }
}

/// Stops the program behind a [`Program`].
pub trait ProgramProcess {
    /// Asks the program to exit, as `SIGTERM` does.
    fn terminate(&self) -> LocalFuture<'_, Result<(), Error>>;

    /// Ends the program.
    fn kill(&self) -> LocalFuture<'_, Result<(), Error>>;
}

/// A connection to a port in an agent's guest, ready to carry a client's bytes.
pub trait GuestBytes {
    /// Passes bytes both ways until both have ended, passing on the end of each way as it comes, as TCP does.
    /// Dropping it closes the guest's connection.
    fn relay<'a>(
        self: Box<Self>,
        reader: Box<dyn AsyncRead + Unpin + 'a>,
        writer: Box<dyn AsyncWrite + Unpin + 'a>,
    ) -> LocalFuture<'a, Result<(), Error>>;
}

/// Relays `stream` over the client's connection until it ends.
pub(super) async fn serve<S>(connection: BufReader<S>, stream: Stream, server: &Server)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match stream {
        Stream::Program(program) => serve_program(connection, program, server).await,
        Stream::Bytes(guest) => {
            // The buffer holds anything the client sent after its request, which belongs to the guest.
            let (reader, writer) = tokio::io::split(connection);
            tokio::select! {
                relayed = guest.relay(Box::new(reader), Box::new(writer)) => {
                    if let Err(error) = relayed {
                        tracing::debug!(%error, "relaying a connection to a guest's port failed");
                    }
                }
                () = server.shutdown_requested() => {}
            }
        }
    }
}

/// The most input the relay holds for a program that has not taken it yet. Beyond it the relay stops reading the
/// client's frames, which pushes back on the client.
const MAX_QUEUED_INPUT: usize = 64 * 1024;

/// How long a program may leave a full queue of input untaken while the relay reads none of the client's frames.
/// Behind that input, a client that detaches or goes away would go unnoticed for as long as the program does not read,
/// and the program would stay. A program in a terminal then has the client's frames read again and the input in them
/// dropped, as a terminal does when its input buffer is full. A command's input is a file or a pipe, of which no byte
/// may go missing, so it only ever pushes back, and the client is sent an empty output frame instead, which fails once
/// the client has gone. Each [`INPUT_STALL`] that passes without the program taking input sends another.
const INPUT_STALL: Duration = Duration::from_secs(5);

/// `agentd` has asked the program to exit, and says why once it has.
struct Detaching {
    ended: Ended,
    deadline: Instant,
    killed: bool,
}

/// Relays `program` over `stream` until it exits, then tells the client why and returns.
///
/// The client leaves by closing the connection, or a terminal's client by sending `detach`. Either way the program is
/// asked to exit and killed after [`DETACH_GRACE`]. Its exit then counts as a detach, whatever its code, since `agentd`
/// asked for it.
///
/// Input to the program and output to the client each have one write in flight, and neither holds up the other. A
/// program that does not read its input would otherwise stop its own output, and with it the program, and a client
/// that does not read its output would keep `agentd` from stopping.
async fn serve_program<S>(stream: BufReader<S>, program: Program, server: &Server)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Program {
        io,
        mut events,
        process,
    } = program;
    let (reader, writer) = tokio::io::split(stream);
    let mut frames = FrameReader::new(reader);
    // The writer, while no output is on its way to the client.
    let mut writer = Some(writer);
    let mut drawing: Option<LocalFuture<'_, (WriteHalf<BufReader<S>>, bool)>> = None;
    let mut client = Client::new(&io);
    // What the program is taking now.
    let mut sending: Option<LocalFuture<'_, Result<(), sandbox::Error>>> = None;
    let mut detaching: Option<Detaching> = None;

    let ended = loop {
        if sending.is_none() {
            sending = client.next_for(&io);
        }
        let deadline = detaching.as_ref().map(|detaching| detaching.deadline);
        let stall = client.stalls_at();
        // Not stopping already, so a stop only starts once.
        let running = detaching.is_none();
        tokio::select! {
            // The client's frames first, so a flood of output does not hold back its detach.
            biased;
            frame = frames.next(), if client.takes_frames() => {
                if let Some(ended) = client.take(frame)
                    && detaching.is_none()
                {
                    detaching = Some(detach(&*process, ended).await);
                }
            }
            sent = in_flight(&mut sending) => {
                sending = None;
                client.took();
                if let Err(error) = sent {
                    tracing::debug!(%error, "writing to a program failed");
                }
            }
            (returned, written) = in_flight(&mut drawing) => {
                drawing = None;
                writer = Some(returned);
                if !written {
                    client.gone();
                    if detaching.is_none() {
                        detaching = Some(detach(&*process, Ended::Detached).await);
                    }
                }
            }
            // No more output while some is on its way, which pushes back on the program.
            event = events.next(), if drawing.is_none() => match event {
                Some(Ok(ProgramEvent::Output(bytes))) => drawing = draw(&client, &mut writer, bytes, Frame::Output),
                Some(Ok(ProgramEvent::ErrorOutput(bytes))) => {
                    drawing = draw(&client, &mut writer, bytes, Frame::ErrorOutput);
                }
                Some(Ok(ProgramEvent::Exited(code))) => {
                    break detaching.map_or(Ended::Exited(code), |detaching| detaching.ended);
                }
                Some(Ok(ProgramEvent::Failed(message))) => break Ended::Error(message),
                Some(Ok(ProgramEvent::Ended(ended))) => break ended,
                Some(Ok(ProgramEvent::Other)) => {}
                Some(Err(error)) => {
                    tracing::debug!(%error, "a program stopped answering");
                    kill(&*process).await;
                    break Ended::Error("the program stopped answering".into());
                }
                None => {
                    kill(&*process).await;
                    break Ended::Error("the program stopped answering".into());
                }
            },
            () = server.shutdown_requested(), if running => {
                detaching = Some(detach(&*process, Ended::Error(AGENTD_STOPPING.into())).await);
            }
            () = sleep_until(stall), if stall.is_some() => {
                if client.stall() && drawing.is_none() {
                    drawing = draw(&client, &mut writer, Bytes::new(), Frame::Output);
                }
            }
            () = sleep_until(deadline), if deadline.is_some() => {
                let Some(detaching) = detaching.as_mut() else { continue };
                if detaching.killed {
                    break Ended::Error("the program did not stop".into());
                }
                kill(&*process).await;
                detaching.killed = true;
                detaching.deadline = Instant::now() + DETACH_GRACE;
            }
        }
    };

    // Output cut off in the middle of a frame leaves nothing the client could read after it.
    if client.writing
        && drawing.is_none()
        && let Some(mut stream) = writer
    {
        // A client that does not read is not waited for.
        let _told = tokio::time::timeout(DETACH_GRACE, async {
            if write_frame(&mut stream, &Frame::Ended(ended)).await.is_ok() {
                let _closed = stream.shutdown().await;
                // Until the client closes, as the design says, so that unread input does not reset the connection.
                let _skipped = frames.skip_to_end().await;
            }
        })
        .await;
    }
}

/// Starts writing `bytes` to the client as frames made by `frame`, unless the client is gone.
fn draw<'a, W: AsyncWrite + Unpin + 'a>(
    client: &Client,
    writer: &mut Option<W>,
    bytes: Bytes,
    frame: fn(Bytes) -> Frame,
) -> Option<LocalFuture<'a, (W, bool)>> {
    if !client.writing {
        return None;
    }
    let mut stream = writer.take()?;
    Some(Box::pin(async move {
        let written = write_output(&mut stream, bytes, frame).await;
        (stream, written)
    }))
}

/// What a client may send a program besides closing, which the program decides.
#[derive(Clone, Copy, Eq, PartialEq)]
enum Takes {
    /// A terminal's input, size and detach. Input the program leaves untaken is dropped after a while, as a terminal
    /// does.
    Terminal,
    /// Standard input and its end.
    Input,
    /// Nothing, as the program reads no input.
    Nothing,
}

/// How far a program's input is from its end.
#[derive(Clone, Copy, Eq, PartialEq)]
enum InputEnd {
    /// The client may send more.
    Open,
    /// The client has no more, so the program's input is closed once it has taken what is queued.
    Ending,
    /// The program's input is closed, or being closed.
    Closed,
}

/// What the relay knows of the client, and what it sent that the program has not taken yet.
struct Client {
    /// Whether the client still sends frames.
    reading: bool,
    /// Whether the client can still be written to.
    writing: bool,
    takes: Takes,
    queued: BytesMut,
    resized: Option<TerminalSize>,
    input: InputEnd,
    /// Since when the queue has been full while the program took nothing.
    full_since: Option<Instant>,
    /// The program has left a full queue untaken for [`INPUT_STALL`], so input that follows is dropped.
    stalled: bool,
}

impl Client {
    fn new(io: &ProgramIo) -> Self {
        Self {
            reading: true,
            writing: true,
            takes: match io {
                ProgramIo::Terminal(_) => Takes::Terminal,
                ProgramIo::Execution(Some(_)) => Takes::Input,
                ProgramIo::Execution(None) => Takes::Nothing,
            },
            queued: BytesMut::new(),
            resized: None,
            input: InputEnd::Open,
            full_since: None,
            stalled: false,
        }
    }

    /// Whether to read the client's next frame: not once it stopped, nor while too much input waits for a program
    /// that is still taking it.
    fn takes_frames(&self) -> bool {
        self.reading && (!self.full() || self.stalled)
    }

    fn full(&self) -> bool {
        self.queued.len() >= MAX_QUEUED_INPUT
    }

    /// When to stop waiting for the program while a full queue keeps the client's frames unread, as [`INPUT_STALL`]
    /// says.
    fn stalls_at(&self) -> Option<Instant> {
        self.full_since
            .filter(|_| self.reading && !self.takes_frames())
            .map(|since| since + INPUT_STALL)
    }

    /// The program has left a full queue untaken for [`INPUT_STALL`]. Says whether to learn if the client is still
    /// there, for a command, whose input is never dropped.
    fn stall(&mut self) -> bool {
        if self.takes == Takes::Terminal {
            self.stalled = true;
            return false;
        }
        self.full_since = Some(Instant::now());
        true
    }

    /// The program took what it was handed, so a full queue gets [`INPUT_STALL`] again from now.
    fn took(&mut self) {
        self.stalled = false;
        self.full_since = self.full().then(Instant::now);
    }

    /// Takes in one read of the client's frames, and says why the client is leaving when it is.
    fn take(&mut self, frame: std::io::Result<Option<Frame>>) -> Option<Ended> {
        match frame {
            Ok(Some(Frame::Input(bytes))) if self.takes != Takes::Nothing && self.input == InputEnd::Open => {
                if self.full() {
                    tracing::debug!("dropping input for a program that has not taken its input for a while");
                } else {
                    self.queued.extend_from_slice(&bytes);
                    if self.full() {
                        self.full_since = Some(Instant::now());
                    }
                }
                None
            }
            Ok(Some(Frame::Resize(size))) if self.takes == Takes::Terminal => {
                self.resized = Some(size);
                None
            }
            Ok(Some(Frame::EndOfInput)) if self.takes == Takes::Input && self.input == InputEnd::Open => {
                self.input = InputEnd::Ending;
                None
            }
            // The client still reads, and may still close, which stops the writing.
            Ok(Some(Frame::Detach)) if self.takes == Takes::Terminal => Some(Ended::Detached),
            // What follows can no longer be read as frames, but the client can still be told why.
            Ok(Some(frame)) => {
                self.reading = false;
                Some(Ended::Error(format!(
                    "the client sent a frame this stream does not take: {}",
                    frame.name()
                )))
            }
            Err(error) if super::frames::lost(&error) => {
                self.gone();
                Some(Ended::Detached)
            }
            Err(error) => {
                self.reading = false;
                Some(Ended::Error(format!("the client sent a malformed frame: {error}")))
            }
            Ok(None) => {
                self.gone();
                Some(Ended::Detached)
            }
        }
    }

    /// The client closed its connection.
    const fn gone(&mut self) {
        self.reading = false;
        self.writing = false;
    }

    /// Hands the program the latest size, else the input waiting, else the end of its input, if there is any.
    fn next_for<'a>(&mut self, io: &'a ProgramIo) -> Option<LocalFuture<'a, Result<(), sandbox::Error>>> {
        let input: &'a dyn ExecutionInput = match io {
            ProgramIo::Terminal(control) => {
                if let Some(size) = self.resized.take() {
                    return Some(control.resize(size));
                }
                &**control
            }
            ProgramIo::Execution(Some(input)) => &**input,
            ProgramIo::Execution(None) => return None,
        };
        if !self.queued.is_empty() {
            self.full_since = None;
            return Some(input.write_input(self.queued.split().freeze()));
        }
        if self.input == InputEnd::Ending {
            self.input = InputEnd::Closed;
            return Some(input.close_input());
        }
        None
    }
}

/// Completes with what `pending` completes with, and never when there is nothing pending.
async fn in_flight<T>(pending: &mut Option<LocalFuture<'_, T>>) -> T {
    match pending {
        Some(pending) => pending.await,
        None => std::future::pending().await,
    }
}

/// Asks the program to exit, and gives it [`DETACH_GRACE`] to. Asking counts against that time, since the sandbox may
/// not answer at all.
async fn detach(process: &dyn ProgramProcess, ended: Ended) -> Detaching {
    let deadline = Instant::now() + DETACH_GRACE;
    match tokio::time::timeout_at(deadline, process.terminate()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::debug!(%error, "asking a program to exit failed"),
        Err(_) => tracing::debug!("asking a program to exit did not finish"),
    }
    Detaching {
        ended,
        deadline,
        killed: false,
    }
}

/// Kills the program, waiting at most [`DETACH_GRACE`] for the sandbox to take it.
async fn kill(process: &dyn ProgramProcess) {
    match tokio::time::timeout(DETACH_GRACE, process.kill()).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::debug!(%error, "killing a program failed"),
        Err(_) => tracing::debug!("killing a program did not finish"),
    }
}

/// Writes `bytes` as frames made by `frame`, and no bytes as one empty frame. Says whether the client took them.
async fn write_output<W: AsyncWrite + Unpin>(writer: &mut W, bytes: Bytes, frame: fn(Bytes) -> Frame) -> bool {
    if bytes.is_empty() {
        return write_frame(writer, &frame(bytes)).await.is_ok();
    }
    for piece in super::frames::pieces(bytes) {
        if write_frame(writer, &frame(piece)).await.is_err() {
            return false;
        }
    }
    true
}

async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}
