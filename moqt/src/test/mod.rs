#[cfg(test)]
mod driver_test;
#[cfg(all(
    test,
    any(feature = "web-transport-quiche", feature = "web-transport-quinn")
))]
mod http3_test;
#[cfg(all(
    test,
    any(feature = "web-transport-quiche", feature = "web-transport-quinn")
))]
mod messages_test;
#[cfg(test)]
mod mock_test;
#[cfg(doctest)]
mod mode_doctest;
#[cfg(test)]
mod receiver_test;
#[cfg(test)]
mod state_test;
#[cfg(all(
    test,
    any(feature = "transport-quinn", feature = "web-transport-quinn")
))]
mod streams_test;
#[cfg(test)]
mod wake_test;
