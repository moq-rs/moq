//! What a session is for. That is fixed when it begins.
//!
//! | Mode | What the session has |
//! | --- | --- |
//! | [`Endpoint`] | A method for each kind of request, which returns a handle |
//! | [`Relay`] | One place where everything comes out, and one where everything goes in |
//!
//! A session has the methods of its own mode only, and no way to the other one. Both modes can
//! connect and accept. The peer does not learn which one it is.

use std::fmt::Debug;

pub(crate) mod private {
    /// Nobody else can implement it, so there are no other modes.
    pub trait Sealed {
        /// Whether everything comes out as it is, and not in handles.
        const IS_RAW: bool;
    }
}

/// [`Endpoint`] or [`Relay`]. There are no others.
///
/// With it, a function can take any session:
///
/// ```
/// use moqt::MoQTSession;
/// use moqt::mode::Mode;
///
/// fn describe<M: Mode>(session: &MoQTSession<M>) -> String {
///     format!("{:?}, closed: {}", session.version(), session.is_closed())
/// }
/// ```
pub trait Mode: private::Sealed + Debug + Send + Sync + 'static {}

/// For publishers, subscribers and servers: each request has a handle. This is the default.
#[derive(Debug)]
#[non_exhaustive]
pub struct Endpoint;

/// For relays: there are no handles, and everything has the ID of its request.
#[derive(Debug)]
#[non_exhaustive]
pub struct Relay;

impl private::Sealed for Endpoint {
    const IS_RAW: bool = false;
}

impl private::Sealed for Relay {
    const IS_RAW: bool = true;
}

impl Mode for Endpoint {}
impl Mode for Relay {}
