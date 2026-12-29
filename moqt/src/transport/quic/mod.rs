//! Native QUIC: MOQT directly on the streams and datagrams of a connection.

#[cfg(feature = "transport-quiche")]
pub mod quiche;
#[cfg(feature = "transport-quinn")]
pub mod quinn;
