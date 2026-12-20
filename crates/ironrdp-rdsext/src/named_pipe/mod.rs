//! Named pipe redirection channel.
//!
//! The client shares named pipes hosted on the client machine with processes in the session.
//! The server reports connections and disconnections on the session side, and both ends exchange pipe messages.
//! Windows App uses the channel to carry cross-machine UI Automation, which the initialize PDU sets up.
//! The processor tracks the shared pipes and passes server events to a caller-supplied
//! [`NamedPipeHandler`](client::NamedPipeHandler); the host opens and reads the local pipes.

/// Dynamic virtual channel name of named pipe redirection.
pub const CHANNEL_NAME: &str = "Microsoft::Windows::RDS::NamedPipe";

pub mod client;
pub mod pdu;
