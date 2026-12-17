//! Iris Call Protocol v4 (`IC04`): scalable pure-P2P group calling.
//!
//! Shares identical binary wire format, SFrame-style ChaCha20-Poly1305 E2EE,
//! pairwise ECDH sender-key wrapping, BIP-340 Schnorr origin commitments,
//! receiver-driven subscriptions, and Rendezvous HRW topology with `iris-meet`
//! and `iris-chat` web while keeping 1:1 `IC03` calls on port `39511` intact.
pub mod crypto;
pub mod forwarder;
pub mod session;
pub mod subscriptions;
pub mod topology;
pub mod wire;

#[cfg(test)]
mod session_tests;
#[cfg(test)]
mod tests;
