//! Versioned Control API with JSON-RPC 2.0/JSONL and replaceable stream transports.

mod client;
mod device_sign_in;
mod frames;
mod protocol;
mod relay;
mod server;
mod socket;
mod streams;

pub use client::{
    AgentLease, Client, Connection, Connector, GuestStream, Output, ProgramInput, ProgramOutput, RemoteProgram,
};
pub use frames::Ended;
pub use protocol::{DaemonInfo, DialTarget, PROTOCOL_VERSION, ResponseError};
pub use relay::{GuestBytes, OwnEvent, Program, ProgramProcess, Stream};
pub use server::{
    AccountsApi, AgentApi, AuthenticationApi, ConvergenceApi, ErrorHandler, ExecutionApi, KeepCredential, SecretsApi,
    Server, SessionApi, SshAccessApi, StreamApi, VncAccessApi, VolumeApi,
};
pub use streams::Streams;
