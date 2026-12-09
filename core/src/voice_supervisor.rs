//! Voice as supervisor: the pure router and the live state it reads, the session's Admin token,
//! the loopback client and the supervisor loop. Only `mod` lines.

pub mod live_state;
pub mod prompt;
pub mod router;
pub mod session;
pub mod supervisor;
#[cfg(test)]
mod supervisor_tests;
pub mod token;
