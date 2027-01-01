// An application has to write it this way: the types are `non_exhaustive`.
#![allow(clippy::field_reassign_with_default)]
// One range is not the numbers in it.
#![allow(clippy::single_range_in_vec_init)]

mod allocator;
mod event_limit_test;
mod fuzz_test;
mod known_namespaces_test;
mod memory_test;
mod moq_codec_test;
mod moq_consumers_test;
mod moq_delivery_timer_test;
mod moq_filters_test;
mod moq_framer_test;
mod moq_session_delivery_timeout_tests;
mod moq_session_fetch_tests;
mod moq_session_fill_tests;
mod moq_session_flow_control_tests;
mod moq_session_host_tests;
mod moq_session_namespace_tests;
mod moq_session_object_delivery_tests;
mod moq_session_publish_tests;
mod moq_session_random_tests;
mod moq_session_range_filter_tests;
mod moq_session_request_update_tests;
mod moq_session_subscribe_tests;
mod moq_session_test_common;
mod moq_session_tests;
mod moq_session_track_status_tests;
mod moq_track_properties_test;
mod moq_types_test;
mod moq_varint_test;
mod object_receiver_test;
mod peer_request_ids_test;
mod polling_test;
mod range_filters_test;
mod request_receive_limit_test;
mod request_stream_limits_test;
mod request_timeout_test;
mod uni_stream_queue_test;
mod unread_streams_test;

use bytes::{BufMut, Bytes, BytesMut};

use crate::error::ParseError;
use crate::{Error, MoQPublishError, SessionCloseErrorCode};

/// Hex digits, with spaces anywhere. A word after `'` is text: `02 'ab`.
fn hex(text: &str) -> Bytes {
    let mut bytes = BytesMut::new();
    for word in text.split_whitespace() {
        match word.strip_prefix('\'') {
            Some(text) => bytes.put_slice(text.as_bytes()),
            None => {
                assert!(word.len() % 2 == 0, "{word}");
                for i in (0..word.len()).step_by(2) {
                    bytes.put_u8(u8::from_str_radix(&word[i..i + 2], 16).expect(word));
                }
            }
        }
    }
    bytes.freeze()
}

fn code(error: ParseError) -> SessionCloseErrorCode {
    match error {
        ParseError::Underflow => panic!("not enough data"),
        ParseError::Invalid { code, .. } => code,
    }
}

fn is_api_error(error: &Error) -> bool {
    matches!(
        error,
        Error::MoQPublishError(MoQPublishError::ApiError(_) | MoQPublishError::MalformedTrack(_))
    )
}
