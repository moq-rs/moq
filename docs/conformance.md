# Conformance table

Which rules of [draft 18](rfc/draft-ietf-moq-transport-18.txt) and [draft 22](rfc/draft-ietf-moq-transport-22.txt) the library follows,
and which test shows it. Each phase of the work adds the rules of its own area. All areas have their rules here now; note 3 lists what is left out.

- **Rule** is a summary in our own words. The text of the draft decides.
- **Level**: `MUST` and `SHOULD` stand also for their negative forms. Where a draft states a format or an action without such a word, it is `MUST`. A `MAY` is listed only if we have to cope with a peer that uses it.
- **18** and **22** are the sections of the drafts. `-` means that the rule does not exist there.
- **Phase** is when it is built. **Test** is the name of the test, or the reason why there is none.
- "Close X" means: close the session with the code X. Where a draft names no code, the rule says so and gives our choice.

## Session establishment

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| EST-1 | Over QUIC, the DATAGRAM extension is negotiated | MUST | 3.1 | 6.2 | 5 | no_datagram_extension_is_no_session |
| EST-2 | The version is chosen by ALPN: `moqt-18`, `moqt-22` | MUST | 3.1 | 6.2 | 1, 5 | versions_have_their_alpn, alpn_chooses_the_version, no_common_version_is_no_session |
| EST-3 | Over WebTransport, the version is offered in `WT-Available-Protocols` | MUST | 3.1.3 | 6.2.1 | 10 | the_version_is_a_protocol_of_web_transport, a_client_without_our_version |
| EST-4 | Over WebTransport, the `moqt` URI becomes an `https` URI for the CONNECT request | MUST | 3.1.3 | 6.2.1 | 10 | the_uri_becomes_an_https_uri_and_comes_back, the_uri_reaches_the_server |

## Control streams

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| CTL-1 | Each side opens one unidirectional control stream, and SETUP is the first message on it | MUST | 3.3 | 6.3 | 2 | two_sessions_connect_in_every_order, the_control_stream_comes_first_with_our_setup, setup_comes_once |
| CTL-2 | A control stream stays open as long as the session. If the peer ends it: close PROTOCOL_VIOLATION | MUST | 3.3 | 6.3 | 2 | control_streams_stay_open |
| CTL-3 | Request and data streams that arrive before setup is complete are buffered | SHOULD | 3.3 | 6.3 | 2 | early_streams_wait_for_the_setup, two_sessions_connect_in_every_order; with limits (see note 8): early_streams_have_a_limit, early_streams_do_not_fill_the_memory |
| CTL-4 | A peer that does not buffer may reset such streams: at 18 only bidirectional ones, at 22 both kinds | MAY | 3.3 | 6.3 | 3 | a_peer_that_resets_early_streams |
| CTL-5 | A peer may send other control messages right after its SETUP, without waiting for ours | MAY | 10.3 | 9.1 | 2 | goaway_may_follow_setup_at_once |
| CTL-6 | Parameters that need negotiation are not sent before the peer's SETUP arrived | SHOULD | 3.3 | 6.3 | 3 | requests_wait_for_the_control_stream; what needs negotiation is refused until it is built: mistakes_of_the_application |

## Stream and datagram types

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| TYP-1 | A unidirectional stream starts with its type: SETUP `0x2F00`, FETCH_HEADER `0x05`, SUBGROUP_HEADER `0b0XX1XXXX`, PADDING `0x132B3E28` | MUST | 3.4 | 6.4.1 | 1 | stream_types |
| TYP-2 | An unknown stream type closes the session. No code is named; we use PROTOCOL_VIOLATION | MUST | 3.4 | 6.4.1 | 2 | unknown_stream_types_close_the_session |
| TYP-3 | A bidirectional stream starts with one of the seven request messages. Anything else: close PROTOCOL_VIOLATION | MUST | 3.3 | 6.3 | 2 | request_streams_start_with_a_request |
| TYP-4 | A datagram starts with its type. An unknown one closes the session. No code is named; we use PROTOCOL_VIOLATION | MUST | 11 | 11 | 2 | bad_datagrams_close_the_session |
| TYP-5 | Everything received on a padding stream or in a padding datagram (`0x132B3E29`) is discarded | MUST | 11.5 | 11.5 | 2 | padding_is_discarded |
| TYP-6 | Padding that we send is all zeros | MUST | 11.5 | 11.5 | 1 | padding |
| TYP-7 | Either side may cancel a padding stream at any time, with no effect on the session | MAY | 11.5.1 | 11.5.1 | 2 | padding_is_discarded |

## Integers and common structures

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| INT-1 | The leading one bits of the first byte give the length, 1 to 9 bytes. All 64-bit values can be encoded | MUST | 1.4.1 | 8.1 | 1 | varint_examples_of_the_draft, varint_round_trip_at_every_length |
| INT-2 | An encoding longer than needed is valid | MUST | 1.4.1 | 8.1 | 1 | varint_longer_than_needed |
| KVP-1 | A Key-Value-Pair holds its type as the difference to the previous type, or to 0 for the first | MUST | 1.4.3 | 8.3 | 1 | key_values_are_delta_coded_and_sorted |
| KVP-2 | A type that would pass 2^64 - 1 is not sent. If received: close PROTOCOL_VIOLATION | MUST | 1.4.3 | 8.3 | 1 | key_value_type_overflow |
| KVP-3 | An even type has one integer as its value, an odd type a length and that many bytes | MUST | 1.4.3 | 8.3 | 1 | key_values_are_delta_coded_and_sorted |
| KVP-4 | A value longer than 2^16 - 1 bytes: close PROTOCOL_VIOLATION | MUST | 1.4.3 | 8.3 | 1 | key_value_length_limit |
| KVP-5 | A known type with a value of the wrong form: close KEY_VALUE_FORMATTING_ERROR | MUST | 1.4.3 | 8.3 | 1 | setup_options |
| RSN-1 | A reason phrase longer than 1024 bytes: close PROTOCOL_VIOLATION | MUST | 1.4.4 | 8.5 | 1 | reasons_and_uris_have_limits |
| RSN-2 | A reason phrase is UTF-8. No reaction to other bytes is named; we keep the session | MUST | 1.4.4 | 8.5 | 1 | reasons_and_uris_have_limits |
| NAM-1 | An empty field in a track namespace: close PROTOCOL_VIOLATION | MUST | 2.4.1 | 8.7 | 1 | names_have_limits |
| NAM-2 | More than 32 fields in a track namespace: close PROTOCOL_VIOLATION | MUST | 2.4.1 | 8.7 | 1 | names_have_limits |
| NAM-3 | A track namespace or full track name longer than 4,096 bytes: close PROTOCOL_VIOLATION | MUST | 2.4.1 | 8.7 | 1 | names_have_limits |

## Control messages

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| MSG-1 | A message is a type (integer), a length (16 bits) and a body | MUST | 10 | 9 | 1 | message_framing |
| MSG-2 | The length does not match the body: close PROTOCOL_VIOLATION | MUST | 10 | 9 | 1 | length_that_does_not_match |
| MSG-3 | An unknown message type closes the session. No code is named; we use PROTOCOL_VIOLATION | MUST | 10 | 9 | 1 | every_message_has_a_vector |
| MSG-4 | Requests are the first message on a request stream; the table in the draft says which stream each message belongs to | MUST | 10 | 9 | 2 | request_streams_start_with_a_request, only_goaway_follows_setup_on_the_control_stream |
| MSG-5 | PUBLISH_STATE_NOTIFY `0x22` exists only at 22; at 18 it is an unknown type | MUST | - | 9 | 1 | every_message_has_a_vector |
| MSG-6 | PUBLISH_OK is a REQUEST_OK (`0x7`), never `0x1E` (see note 1) | MUST | 10.5 | 9.3 | 1 | messages_match_the_drafts, every_message_has_a_vector |
| PAR-1 | Parameters are sent in ascending order of type, each type as the difference to the previous one | MUST | 10.2 | 9.20 | 1 | messages_match_the_drafts |
| PAR-2 | A type that would pass 2^64 - 1: close PROTOCOL_VIOLATION | MUST | 10.2 | 9.20 | 1 | bad_parameters |
| PAR-3 | An unknown parameter: close PROTOCOL_VIOLATION | MUST | 10.2 | 9.20 | 1 | bad_parameters |
| PAR-4 | A parameter in a message that does not allow it: close PROTOCOL_VIOLATION | MUST | 10.2.1 | 9.20.1 | 1 | allowed_parameters_match_the_drafts, bad_parameters |
| PAR-5 | We never repeat a parameter, unless its definition allows it | MUST | 10.2 | 9.20 | 1 | None: our types hold each parameter only once |
| PAR-6 | A parameter repeated by the peer against its definition: close PROTOCOL_VIOLATION | SHOULD | 10.2 | 9.20 | 1 | bad_parameters, parameters_that_may_repeat |
| PAR-7 | A control message is at most 2^16 - 1 bytes long. A longer one is refused before it is sent | MUST | 10.2 | 9.20 | 1 | what_a_version_cannot_say_is_refused |

## SETUP

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| SET-1 | Setup options are Key-Value-Pairs that fill the whole message | MUST | 10.3 | 9.1 | 1 | messages_match_the_drafts |
| SET-2 | An unknown option is ignored, also when it is repeated | MUST | 10.3 | 9.1 | 1 | setup_options |
| SET-3 | We never repeat an option, unless its definition allows it | MUST | 10.3 | 9.1 | 1 | None: our type holds each option only once |
| SET-4 | SETUP contains every option that the version requires | MUST | 3.2 | 6.3.2 | 2 | the_control_stream_comes_first_with_our_setup (neither version requires an option of every endpoint) |
| SET-5 | AUTHORITY is sent only by a client and only over QUIC, with the authority of the URI | MUST | 10.3.1.1 | 9.1.1 | 2, 5 | options_that_we_cannot_send_are_refused, the_uri_reaches_the_server |
| SET-6 | AUTHORITY from a server, over WebTransport, or not supported by us: close INVALID_AUTHORITY | MUST | 10.3.1.1 | 9.1.1 | 2 | path_and_authority_come_only_from_a_quic_client, the_application_can_close_with_a_reason |
| SET-7 | AUTHORITY that is no valid authority: close MALFORMED_AUTHORITY | MUST | 10.3.1.1 | 9.1.1 | 2 | authorities, path_and_authority_come_only_from_a_quic_client |
| SET-8 | PATH is sent only by a client and only over QUIC, with the path of the URI and `?` and the query, if any | MUST | 10.3.1.2 | 9.1.2 | 2, 5 | options_that_we_cannot_send_are_refused, the_uri_reaches_the_server |
| SET-9 | PATH from a server, over WebTransport, or not supported by us: close INVALID_PATH | MUST | 10.3.1.2 | 9.1.2 | 2 | path_and_authority_come_only_from_a_quic_client, the_application_can_close_with_a_reason |
| SET-10 | PATH that is no valid path: close MALFORMED_PATH | MUST | 10.3.1.2 | 9.1.2 | 2 | paths, path_and_authority_come_only_from_a_quic_client |
| SET-11 | No MAX_AUTH_TOKEN_CACHE_SIZE means 0: the peer may not use token aliases. We do not send it | MUST | 10.3.1.3 | 9.1.3 | 2 | the_control_stream_comes_first_with_our_setup, options_that_we_cannot_send_are_refused |
| SET-12 | A token in SETUP that wants to register but does not fit the cache is used by value; the session goes on | MUST | 10.3.1.4 | 9.1.4 | 2 | tokens_in_setup |
| SET-13 | A server that gets a token with DELETE or USE_ALIAS in SETUP: close PROTOCOL_VIOLATION | MUST | 10.2.2 | 9.1.4 | 2 | tokens_in_setup |
| SET-14 | A token that cannot be decoded: close KEY_VALUE_FORMATTING_ERROR | MUST | 10.2.2 | 8.9 | 1 | auth_tokens, bad_parameters |
| SET-15 | MOQT_IMPLEMENTATION is sent with name and version, unless it is turned off | SHOULD | 10.3.1.5 | 9.1.5 | 2 | the_control_stream_comes_first_with_our_setup, options_that_we_cannot_send_are_refused |
| SET-16 | No MAX_FILTER_RANGES means 0: the peer may not send range filters, and a request with one gets REQUEST_ERROR with INVALID_FILTER. We send 64, unless the application says something else | MUST | - | 9.1.6 | 3, 12 | the_control_stream_comes_first_with_our_setup, what_the_peer_may_ask_for |
| SET-17 | MAX_REQUEST_UPDATES: missing and 0 both mean no limit. We send a value above 0 (see note 2) | MUST | - | 9.1.7 | 2 | the_control_stream_comes_first_with_our_setup, options_that_we_cannot_send_are_refused |
| SET-18 | We keep to the peer's MAX_REQUEST_UPDATES on each request stream | MUST | - | 9.1.7 | 3 | too_many_updates, updates_of_our_own |
| SET-19 | More updates than we allow on one stream: close TOO_MANY_REQUEST_UPDATES | MUST | - | 9.1.7 | 3 | too_many_updates |

## Message contents

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| CNT-1 | A parameter of one byte with a value that is not defined (FORWARD, GROUP_ORDER, INCLUDE_PROPERTIES): close PROTOCOL_VIOLATION | MUST | 10.2.8, 10.2.12 | 9.20 | 1 | bad_parameters |
| CNT-2 | A location filter with an unknown type, or an end after group 2^64 - 1: close PROTOCOL_VIOLATION | MUST | 5.1.2 | 9.20.9 | 1 | bad_parameters |
| CNT-3 | REQUEST_OK has track properties only as the answer to TRACK_STATUS; elsewhere: close PROTOCOL_VIOLATION | MUST | 10.5 | 9.3 | 1 | request_ok_has_properties_only_for_track_status |
| CNT-4 | DEFAULT_PUBLISHER_GROUP_ORDER other than 1 or 2, or DYNAMIC_GROUPS above 1: close PROTOCOL_VIOLATION. We do the same for a DEFAULT_PUBLISHER_PRIORITY above 255, which the drafts only call invalid | MUST | 12.4, 12.5, 12.6 | 10.4, 10.5, 10.6 | 1 | bad_track_properties |
| CNT-5 | IMMUTABLE_PROPERTIES that hold themselves or cannot be parsed make the track malformed, but do not end the session | MUST | 12.7 | 10.7 | 1 | bad_track_properties |
| CNT-6 | The end of a FETCH range is one past the last object at 18 (see note 4), and the last object at 22 | MUST | 10.12 | 9.11 | 1 | end_of_a_fetch_at_draft_18, messages_match_the_drafts |

## Data streams and datagrams

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| DAT-1 | A subgroup header with SUBGROUP_ID_MODE 3, or without bit 4: close PROTOCOL_VIOLATION | MUST | 11.4.2 | 11.3.1 | 1 | stream_types |
| DAT-2 | An Object ID above 2^64 - 1 after adding a delta: close PROTOCOL_VIOLATION | MUST | 11.4.2, 11.4.4.1 | 11.3.1, 11.4.1.1 | 1 | bad_subgroup_objects, bad_fetch_objects |
| DAT-3 | A stream that ends inside an object: close PROTOCOL_VIOLATION | SHOULD | 11.4 | 11.3 | 1 | bad_subgroup_objects |
| DAT-4 | An unknown object status, or properties on an object that is not normal: close PROTOCOL_VIOLATION | MUST | 11.2.1.1, 11.2.1.2 | 11.1.1, 11.1.2 | 1 | bad_subgroup_objects, bad_datagrams |
| DAT-5 | The first object of a FETCH response has a group and an object ID, and refers to nothing before it. Otherwise: close PROTOCOL_VIOLATION | MUST | 11.4.4.1 | 11.4.1.1 | 1 | bad_fetch_objects |
| DAT-6 | A Group ID out of range after adding or, in descending order, subtracting a delta: close PROTOCOL_VIOLATION | MUST | 11.4.4.1 | 11.4.1.1 | 1 | bad_fetch_objects, fetch_response_in_descending_order |
| DAT-7 | Serialization Flags of 128 or more that are no End of Range: close PROTOCOL_VIOLATION. End of Timed-Out Range `0x20C` exists only at 22 | MUST | 11.4.4 | 11.4.1 | 1 | bad_fetch_objects, fetch_response_with_ranges |
| DAT-8 | After an End of Range, the next object takes group and ID from it, but subgroup and priority from the last object (see note 5) | MUST | 11.4.4.2 | 11.4.1.2 | 1 | fetch_response_with_ranges, bad_fetch_objects |
| DAT-9 | A datagram type with an unknown bit, with bit 4, or with both a status and End of Group: close PROTOCOL_VIOLATION | MUST | 11.3.1 | 11.2.1 | 1 | bad_datagrams |
| DAT-10 | A datagram that announces properties of length 0: close PROTOCOL_VIOLATION | MUST | 11.3.1 | 11.2.1 | 1 | bad_datagrams |

## Request ID

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| RID-1 | A client uses 0, 2, 4 and so on, a server 1, 3, 5. Each request takes the next one, REQUEST_UPDATE too | MUST | 10.1 | 6.4.2.1 | 3 | our_request_ids, the_ids_of_our_updates |
| RID-2 | An ID of the wrong parity, or one used before: close INVALID_REQUEST_ID | MUST | 10.1 | 6.4.2.1 | 3 | request_ids_of_the_peer, the_ids_of_updates, request_ids_in_any_order |

## Requests

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| REQ-1 | A request gets exactly one answer. A second one: close PROTOCOL_VIOLATION | SHOULD | 5.1 | 3.1 | 3 | wrong_answers, wrong_messages_on_a_publish |
| REQ-2 | To cancel, an endpoint resets its half of the stream and sends STOP_SENDING for the other | SHOULD | 3.3.2 | 6.4.2.3 | 3 | cancelling_a_subscription_in_every_order, cancelling_a_publish, a_stream_that_ends_too_early |
| REQ-3 | FIN is not a cancel. If a message that has to come is missing, the request has failed. At 18 we do the same | MUST | - | 6.4.2.2 | 3 | a_stream_that_ends_too_early, a_publish_without_an_answer, wrong_messages_on_a_publish |
| REQ-4 | The requester ends its half after the other side has ended. At 18 we do the same | SHOULD | - | 6.4.2.2 | 3 | publish_done_with_all_streams, unknown_codes_do_not_close_the_session |
| REQ-5 | A token alias from the peer without a cache of ours: close AUTH_TOKEN_CACHE_OVERFLOW or UNKNOWN_AUTH_TOKEN_ALIAS | MUST | 10.2.2 | 8.9 | 3 | tokens_that_need_a_cache |

## Subscriptions

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| SUB-1 | At most one subscription for each track and role. The second one gets REQUEST_ERROR with DUPLICATE_SUBSCRIPTION | MUST | 5.1 | - | 3 | a_second_subscription_to_a_track, a_publish_of_a_track_that_we_have |
| SUB-2 | Our own SUBSCRIBE that has no answer ends before we accept a PUBLISH of the same track | MUST | 5.1 | - | 3 | our_subscribe_gives_way, publish_and_subscribe_cross |
| SUB-3 | Several subscriptions to one track are independent | MAY | - | 3.1 | 3 | a_second_subscription_to_a_track, a_publish_of_a_track_that_we_have |
| SUB-4 | The publisher sends only objects that the Location Filter selects | MUST | 5.1.2 | 3.3.1 | 3 | location_filters, the_publisher_keeps_to_the_filter |
| SUB-5 | A range that ends inside a group is asked for up to the end of the group, and the session drops the rest (our choice) | MUST | 5.1.2 | - | 3 | a_range_that_ends_inside_a_group |
| SUB-6 | No objects are sent while FORWARD is 0 | MUST | 10.2.12 | 3.1.1 | 3 | an_update_changes_the_subscription, the_subscriber_agrees_to_what_was_proposed |
| SUB-7 | The publisher may send data before its PUBLISH is accepted. After a rejection, the receiver drops it | MAY | 5.1 | 3.1 | 3 | publishing_in_every_order |
| SUB-8 | The subscriber's settings for a PUBLISH are in PUBLISH_OK, with defaults for what is missing | MUST | 10.5 | - | 3 | the_subscriber_changes_what_was_proposed, an_answer_without_parameters |
| SUB-9 | The subscriber changes what PUBLISH proposes with a REQUEST_UPDATE. It cannot change GROUP_ORDER | MUST | - | 9.8 | 3 | the_subscriber_changes_what_was_proposed, the_group_order_of_a_publish |
| SUB-10 | A track with a mandatory property that we do not know: a PUBLISH gets UNSUPPORTED_EXTENSION, a SUBSCRIBE is cancelled | MUST | 2.5.1 | 3.7 | 3 | track_properties_that_we_do_not_know, a_publish_with_properties_that_we_do_not_know |

## REQUEST_UPDATE

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| UPD-1 | Only the subscriber updates a SUBSCRIBE. An update from the publisher: close PROTOCOL_VIOLATION. At 18 we do the same | MUST | - | 9.5 | 3 | wrong_answers, updates_that_are_refused |
| UPD-2 | Both sides may update a PUBLISH, once it is accepted | MAY | 10.9 | 9.5 | 3 | updates_of_a_publish_in_both_directions |
| UPD-3 | Every update gets an answer, in the order of the updates | MUST | 10.9 | 9.5 | 3 | answers_go_out_in_order, updates_and_the_end_cross |
| UPD-4 | After an update that failed, the publisher ends the subscription with PUBLISH_DONE and UPDATE_FAILED | MUST | 10.9.1 | 9.5.1 | 3 | a_failed_update, updates_of_a_publish_in_both_directions |
| UPD-5 | What an update leaves out stays as it is | MUST | 10.9 | 9.5 | 3 | an_update_changes_the_subscription |

## Track aliases and delivery

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| ALI-1 | An alias of the peer that belongs to another track with a live subscription: close DUPLICATE_TRACK_ALIAS | MUST | 11.1 | 3.1.3 | 3 | one_alias_for_two_tracks |
| ALI-2 | Data with an unknown alias is dropped or kept for a short time | MAY | 11.4.2 | 3.1.3.1 | 3 | data_waits_for_its_alias, datagrams_without_an_alias_have_a_limit, held_streams_have_a_limit, datagrams_of_the_track_before |
| ALI-3 | Late data of a subscription that has ended is discarded quickly | SHOULD | 11.1 | 3.1.3 | 3 | aliases_that_have_ended, publish_done_with_all_streams |
| ALI-4 | If subscriptions share an alias, each object goes to those whose filters select it | MUST | - | 3.1 | 3 | a_shared_alias, a_subgroup_that_is_not_complete, joining_an_open_stream, a_shared_alias_with_a_publish, a_filter_on_its_way |
| DEL-1 | PUBLISH_DONE is sent when all data streams of the subscription are closed, with the number of streams that were opened | MUST | 10.11 | 9.9 | 3 | publish_done_waits_for_credit, publish_done_behind_a_stopped_stream, stop_sending_for_one_stream |
| DEL-2 | The receiver waits for the streams that PUBLISH_DONE counts, but not for ever | SHOULD | 10.11 | 9.9 | 3 | waiting_for_missing_streams, publish_done_with_all_streams, the_wait_follows_the_delivery_timeout (see note 9) |
| DEL-3 | SUBSCRIPTION_ENDED is not a status of PUBLISH_DONE: the end of the filter does not end a subscription | MUST | - | 3.3.1 | 3 | the_end_of_the_filter |
| DEL-4 | A subscriber may stop one subgroup. The publisher resets it, and the subscription goes on | MAY | 11.4.3 | 11.3.2 | 3 | stop_sending_for_one_stream |
| DEL-5 | A stream that is reset in the middle of an object is no error, but a FIN there is: close PROTOCOL_VIOLATION | SHOULD | 11.4 | 11.3 | 3 | a_reset_in_an_object |
| DEL-6 | A relay changes no field of an object | MUST | 9.7 | 7.8 | 3 | every_field_gets_through (the core; the relay in phase 11) |

## FETCH

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| FET-1 | A FETCH gets exactly one FETCH_OK or error, before, between or behind the data | MUST | 5.2, 10.13 | 3.2 | 7 | a_fetch_in_every_order, a_fetch_that_is_refused |
| FET-2 | An empty range gets INVALID_RANGE | MUST | 10.12.3 | 3.2 | 7 | a_range_that_is_empty |
| FET-3 | The groups come in the order that was asked for, the objects of a group always from the first | MUST | 10.12.3 | 3.2.1, 11.4.1 | 7 | the_newest_group_first, a_fetch_from_the_newest_group |
| FET-4 | Only objects in the range are sent, and each once | MUST | 10.12.3 | 3.3.1 | 7 | mistakes_of_the_publisher |
| FET-5 | To cancel, both streams end | MUST | 5.2 | 3.2.4 | 7 | a_fetch_that_is_cancelled, a_subscriber_that_gives_up_a_fetch |
| FET-6 | An End Location before the start: close PROTOCOL_VIOLATION | MUST | 10.13 | 9.12 | 7 | an_answer_that_cannot_be |
| FET-7 | A stream for a FETCH that is not there is stopped | SHOULD | 11.4.4 | 11.4 | 7 | a_stream_of_no_fetch |
| FET-8 | After an update that failed, the data stream is reset | MUST | - | 9.5.1 | 7 | a_failed_update_of_a_fetch |
| FET-9 | Objects that came too late are a gap of their own kind; at 18 they are unknown | MUST | 10.2.5 | 3.2.2, 9.20.5 | 7, 11 | objects_that_timed_out, a_fetch_does_not_wait_for_ever |

## Fills and joining FETCHes

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| FIL-1 | A fill brings what was there before the subscription began, and together they bring each object once | MUST | 10.12.2 | 3.4 | 7 | a_late_subscriber_gets_everything_once |
| FIL-2 | A fill that fails still opens its stream, and resets it | MUST | - | 3.4.1 | 7 | a_fill_that_fails, a_fill_that_fails_is_reset |
| FIL-3 | If the subscription is cancelled, its fills are reset | MUST | - | 3.4.1 | 7 | a_subscription_with_a_fill_is_cancelled |
| FIL-4 | There is no fill while the subscription is paused, and none if there is nothing | MUST | - | 3.4, 3.4.1 | 7 | a_paused_subscription_has_no_fill, nothing_to_fill |
| FIL-5 | A joining FETCH needs a subscription that is there and not paused: otherwise INVALID_JOINING_REQUEST_ID or INVALID_RANGE | MUST | 10.12.2 | - | 7 | joining_fetches_that_are_refused, a_joining_fetch_behind_an_update |

## TRACK_STATUS, notifications and properties

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| STA-1 | TRACK_STATUS has one answer, and nothing after it | MUST | 10.14 | 9.13 | 7 | a_track_status_in_every_order, a_track_status_is_no_subscription |
| STA-2 | PUBLISH_STATE_NOTIFY comes only from the publisher of a subscription. Otherwise: close PROTOCOL_VIOLATION | MUST | - | 9.10 | 7 | a_notification, a_notification_that_cannot_be |
| STA-3 | After SUBSCRIBE, a new group is asked for only if the track has DYNAMIC_GROUPS | MUST | 10.2.13 | 9.20.19 | 13 | a_new_group |
| PRO-1 | A value that a property cannot have: close PROTOCOL_VIOLATION | MUST | 12.4 to 12.6 | 10.5, 10.6 | 3 | bad_track_properties |
| PRO-2 | A property also counts inside IMMUTABLE_PROPERTIES | MUST | 12.7 | 10.7 | 3 | track_properties, a_property_may_stand_anywhere |
| PRO-3 | IMMUTABLE_PROPERTIES twice, or inside themselves, make the track malformed | MUST | 12.7 | 10.7 | 3, 13 | bad_track_properties |
| PRO-4 | With INCLUDE_PROPERTIES 0, the answer has no properties | SHOULD | - | 9.20.21 | 7, 11 | properties_of_the_track_can_be_left_out |

## Namespaces

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| NSP-1 | The first message of the answer is the OK or the error. Anything else: close PROTOCOL_VIOLATION | MUST | 6.1, 6.2, 10.18, 10.19 | 3.6, 4.1, 4.2 | 8 | a_request_in_every_order, reports_that_break_a_rule |
| NSP-2 | A prefix that overlaps with another one of the same type gets PREFIX_OVERLAP, also in an update | MUST | 10.9.2, 10.18, 10.19 | 3.6, 4.2, 9.5.2, 9.20.20 | 8 | prefixes_that_overlap, a_new_prefix_that_overlaps |
| NSP-3 | NAMESPACE_DONE comes only behind its NAMESPACE. Otherwise: close PROTOCOL_VIOLATION | MUST | 10.18 | 4.2 | 8 | reports_that_break_a_rule, reports_that_we_cannot_send |
| NSP-4 | The end of the stream is the end of all its namespaces | SHOULD | 10.18 | 4.2.2 | 8 | ends_of_a_subscription_to_namespaces |
| NSP-5 | After an update that failed, whoever got it closes the stream | MUST | - | 9.5.1 | 8 | an_update_that_fails |
| NSP-6 | The application learns how PUBLISH_NAMESPACE was answered | SHOULD | 6.2 | 4.1 | 8 | a_request_in_every_order |
| NSP-7 | Nobody publishes below `.` and `.session`, and a request for them gets DOES_NOT_EXIST. Other names with a period go to the application | MUST | 3.2.1, 3.2.2 | 2.4.3, 6.5 | 8 | reserved_namespaces |
| NSP-8 | A REDIRECT of such a request names no track: otherwise close PROTOCOL_VIOLATION | MUST | 10.6.1 | 9.4.1 | 8 | a_redirect_that_names_a_track |
| NSP-9 | Only a server sends a URI in a REDIRECT. A server that gets one: close PROTOCOL_VIOLATION | MUST | 10.6.1 | 9.4.1 | 13 | a_redirect_to_another_server |
| NSP-10 | The peer cannot fill our memory with namespaces | SHOULD | 13.7.1 | 15.7.1 | 8 | too_many_namespaces, reports_that_nobody_reads |

## Range filters

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| RNG-1 | Ranges are coded as differences, include both ends, and the last one may have no end | MUST | - | 8.6 | 12 | ranges_have_the_encoding_of_the_draft, ranges_include_both_ends |
| RNG-2 | A difference that would pass 2^64 - 1: REQUEST_ERROR with INVALID_FILTER | MUST | - | 8.6 | 12 | values_that_the_draft_does_not_allow_are_refused, what_the_peer_may_ask_for |
| RNG-3 | An object passes a filter if one of its ranges has it, a set if it passes all of its filters, and all of them if it passes one set | MUST | - | 3.3.2 | 12 | sets_are_alternatives, all_combinations_agree_with_the_definition |
| RNG-4 | The same type, SetID and Property Type twice in a message: REQUEST_ERROR with INVALID_FILTER | MUST | - | 3.3.2 | 12 | no_filter_may_be_there_twice, what_the_peer_may_ask_for |
| RNG-5 | A priority above 255, or a filter for a property that is no number: REQUEST_ERROR with INVALID_FILTER | MUST | - | 9.20.12 to 9.20.14 | 12 | values_that_the_draft_does_not_allow_are_refused |
| RNG-6 | More ranges than MAX_FILTER_RANGES for one subscription or FETCH: REQUEST_ERROR with INVALID_FILTER | MUST | - | 3.3.2, 9.1.6 | 12 | the_limit_counts_what_is_there, what_the_peer_may_ask_for |
| RNG-7 | We keep to the peer's MAX_FILTER_RANGES | MUST | - | 9.1.6 | 12 | what_the_application_may_ask_for |
| RNG-8 | In REQUEST_UPDATE, a filter replaces the old one, an empty one removes it, and one that is left out does not change (see note 11) | MUST | - | 3.3.2 | 12 | an_update_replaces_all_filters_of_its_types, an_update_changes_the_filters |
| RNG-9 | Only objects that pass all filters are sent: Forward, Location Filter and range filters | MUST | - | 3.3.3 | 12 | only_objects_that_pass_are_sent, what_does_not_pass_is_not_on_the_wire, the_priority_of_the_track_counts |
| RNG-10 | If subscriptions share an alias, or an update is under way, the subscriber gets only what its own filters select | MUST | - | 3.1, 3.3.2 | 12 | subscriptions_with_the_same_alias, an_update_at_any_time, the_subscriber_takes_only_what_passes |
| RNG-11 | In a FETCH with filters, a gap means "unknown" and not "does not exist" | MUST | - | 3.2.2 | 12 | a_fetch_with_filters |
| RNG-12 | A fill has the filters of its subscription, unless it brings its own | MUST | - | 3.4, 9.20.15 | 12 | a_fill_inherits_filters |
| RNG-13 | SUBSCRIBE_TRACKS: tracks whose properties do not pass are not offered | MUST | - | 3.3.2, 3.6.1 | 12 | a_track_has_to_pass_too, only_tracks_that_pass_are_offered, an_update_of_the_filters_for_tracks |
| RNG-14 | A relay may refuse SUBSCRIBE_TRACKS with CONFLICTING_FILTERS if there are too many filters | MAY | - | 7.5 | 12 | there_are_not_too_many_filters_for_tracks |
| RNG-15 | A relay puts filters together and passes them on to the publisher | SHOULD | - | 7.5 | - | Not done (see note 12) |

## Priorities

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| PRI-1 | Among several objects, the order is: subscriber priority, publisher priority, then within one request the group order and the lowest Subgroup ID. A lower number goes first | SHOULD | 7.2 | 5.1.2 | 4 | credit_goes_to_the_most_important, priorities_come_first, the_queue_matches_a_simple_one, the_first_object_names_the_subgroup, the_priority_of_a_stream (what the transport is told), important_data_overtakes_the_rest, a_loss_does_not_hold_up_what_is_urgent, the_newest_group_overtakes_older_ones (how it follows that) |
| PRI-2 | Requests with equal priorities all get to send something. The drafts only expect it | SHOULD | 7.2 | 5.1.2 | 4 | equal_requests_take_turns, equal_tracks_share_the_credit, equal_tracks_share_the_room (see note 10) |
| PRI-3 | Control streams go first, then request streams, then objects | SHOULD | 7.2 | 5.1.2 | 2, 5 | the_control_stream_comes_first_with_our_setup (the order in which we ask), important_ones_go_first, numbers_for_the_library_follow_the_order (the transport) |
| PRI-4 | A new subscriber priority also counts for what is not sent yet | SHOULD | 7.1 | 5.1.1 | 4 | a_new_priority_for_open_streams, a_new_priority_for_blocked_streams, a_priority_in_the_answer_to_a_publish |
| PRI-5 | A priority that nobody sets is 128 | SHOULD | 7.3 | 5.1.3 | 3 | a_priority_in_the_answer_to_a_publish, the_priority_of_a_stream |
| PRI-6 | Objects of a fill and of its subscription have an order among them | SHOULD | - | 5.1.2 | 7 | a_fill_and_its_subscription_have_an_order |

## Delivery timeouts

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| TMO-1 | Of the timeouts of publisher and subscriber, the smaller one that is not 0 counts | MUST | 8 | 5.2 | 4 | both_sides_set_timeouts, the_smaller_timeout_counts, an_update_changes_the_timeout |
| TMO-2 | The first object of a subgroup may replace the publisher's timeouts for its subgroup. On any other object they are ignored | MUST | - | 5.2 | 4 | the_first_object_changes_the_timeout, a_first_object_that_names_the_subgroup, timeouts_of_the_first_object |
| TMO-3 | Before an object goes to the transport, its age is checked. If it is too old, the stream is reset with DELIVERY_TIMEOUT | MUST | 8 | 5.2 | 4 | an_object_that_comes_too_late, an_object_that_waits_too_long, the_first_deadline_counts |
| TMO-4 | After that, no new stream is opened for the subgroup | SHOULD | 8 | 5.2 | 4, 9 | credit_that_comes_too_late (a stream that still waits; a new one is up to the application) |
| TMO-5 | Little data waits in the transport, because it cannot time out there | SHOULD | 8 | 5.2 | 4 | the_transport_gets_little_at_a_time |
| TMO-6 | A datagram that is too old is dropped. Both timeouts count for it, the smaller one first | MUST | 8 | 5.2 | 4 | datagrams_that_come_too_late |
| TMO-7 | When all objects of a subgroup are known, its timer starts. If it runs out before the peer has all of it, the stream is reset, also after its FIN | MUST | 8 | 5.2 | 4 | a_subgroup_that_takes_too_long, the_rest_of_a_complete_subgroup, timeouts_after_the_end |
| TMO-8 | The age is checked again before a retransmission, if the transport allows it | SHOULD | 8 | 5.2 | - | none: the QUIC libraries do not allow it |
| TMO-9 | Too much data for a slow subscriber: the publisher may end the subscription with TOO_FAR_BEHIND | MAY | 8 | 5.2 | 4 | memory_stays_under_the_limits, a_full_session_serves_the_most_important (the application is told, and decides) |

## GOAWAY and closing

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| GOA-1 | A client sends GOAWAY only with an empty URI. A server that gets one with a URI: close PROTOCOL_VIOLATION | MUST | 10.4 | 9.2 | 2 | goaway_with_mistakes, goaway_that_we_cannot_send |
| GOA-2 | A URI longer than 8,192 bytes: close PROTOCOL_VIOLATION | MUST | 10.4 | 9.2 | 1 | reasons_and_uris_have_limits |
| GOA-3 | A second GOAWAY on the same stream: close PROTOCOL_VIOLATION | MUST | 10.4 | 9.2 | 2, 7 | goaway_with_mistakes (control stream; request streams in phase 7) |
| GOA-4 | After a GOAWAY on the control stream, the receiver starts no new requests | SHOULD | 10.4 | 9.2 | 2 | after_a_goaway_we_make_no_requests |
| GOA-5 | The sender closes with GOAWAY_TIMEOUT if requests are still open after its timeout | MUST | 10.4 | 9.2 | 2 | goaway_timeout |
| GOA-6 | On a request stream, the sender resets the stream with GOING_AWAY after its timeout | SHOULD | 10.4 | 9.2 | 7 | a_goaway_that_nobody_follows, a_goaway_for_a_fetch, a_goaway_for_one_request |
| GOA-7 | On the control stream, GOAWAY holds a Request ID at 18, and none at 22 | MUST | 10.4 | 9.2 | 1 | messages_match_the_drafts |
| GOA-8 | That Request ID has the wrong parity: close INVALID_REQUEST_ID | MUST | 10.4 | - | 2 | goaway_with_mistakes |
| GOA-9 | Requests at or above that Request ID, and later ones, get REQUEST_ERROR with GOING_AWAY | MUST | 10.4 | - | 3 | requests_that_are_refused, a_draining_session_refuses_requests |
| END-1 | The session is closed with a code that fits the reason | SHOULD | 3.5 | 12.2 | 2 | closing, the_application_can_close_with_a_reason, setup_timeout, goaway_timeout, and all tests that close |

## Relays

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| REL-1 | Any number of subscribers share one subscription, and SUBSCRIBE_OK waits for that of the publisher | MUST | 9.4 | 7.4 | 11 | many_subscribers_share_a_subscription, the_error_of_the_publisher_comes_back |
| REL-2 | SUBSCRIBE goes to all publishers that match | MUST | 9.5 | 7.6 | - | Not done: only the best one is asked (see note 13) |
| REL-3 | While all subscribers are paused, so is the publisher. The first one that is not starts it again | MUST | 9.5 | 7.2, 7.6 | 11 | a_track_that_nobody_wants_now_is_paused, a_paused_subscriber_starts_a_paused_subscription |
| REL-4 | A PUBLISH goes to everybody with SUBSCRIBE_TRACKS for it, but not to somebody whose SUBSCRIBE waited for it | MUST | 9.5 | 7.6 | 11 | a_published_track_goes_to_whoever_wants_it, nobody_gets_a_track_twice |
| REL-5 | NAMESPACE goes to everybody with SUBSCRIBE_NAMESPACE for it | MUST | 6.2, 9.5 | 4.2 | 11 | namespaces_come_and_go |
| REL-6 | Only who may do so can publish | MUST | 9.5 | 7.6, 15.3.3 | 11 | only_what_is_allowed_can_be_published (by prefix; tokens are up to the application) |
| REL-7 | With RENDEZVOUS_TIMEOUT, a SUBSCRIBE waits for its publisher, then gets TIMEOUT. Without: DOES_NOT_EXIST at once | MUST | 10.2.6 | 9.20.6 | 11 | a_subscriber_may_come_before_its_publisher, a_subscriber_waits_only_for_a_while |
| REL-8 | LARGEST_OBJECT is the largest that the publisher has named or sent | MUST | 10.2.11 | 9.20.17 | 11 | a_published_track_goes_to_whoever_wants_it, who_comes_late_begins_with_the_next_object |
| REL-9 | A new group is asked for once, with the largest number | MUST | 10.2.13 | 9.20.19 | 11 | requests_for_a_new_group_go_to_the_publisher_once, requests_for_a_new_group_become_one |
| REL-10 | The publisher does not see the priority, the group order and the delivery timeouts of one subscriber | SHOULD | 7.3, 10.2.3 | 5.1.3, 9.20.3 | 13 | settings_of_one_subscriber_are_not_for_the_publisher |
| REL-11 | Objects of a stream keep their order, and none is left out in the middle | MUST | 9.4 | 7.4, 11.3.2 | 11 | whatever_happens_the_right_objects_arrive, random_steps_leave_nothing_behind |
| REL-12 | What several publishers send is passed on once | SHOULD | 9.3 | 7.3 | 11 | a_new_publisher_takes_the_place_of_the_old_one, another_source_can_take_over |
| REL-13 | A mandatory property that nobody knows: the subscriber gets UNSUPPORTED_EXTENSION | MUST | 2.5.1 | 3.7 | 13 | a_mandatory_property_that_the_relay_does_not_know |
| REL-14 | A malformed track ends for all subscribers with MALFORMED_TRACK, and leaves the cache | MUST | 2.4.2 | 12.1 | 11 | a_malformed_track_ends_for_everybody |
| REL-15 | An object that comes again with something else, or after a gap or an end that excludes it, makes the track malformed. So do two gaps of the same kind in one object | MUST | 9.1, 12.8, 12.9 | 7.1, 10.8, 10.9 | 11, 13 | a_malformed_track_is_noticed, a_fetch_finds_a_malformed_track_too |
| REL-16 | No object leaves the cache after MAX_CACHE_DURATION | MUST | 12.3 | 10.3 | 11 | objects_expire, a_track_may_forbid_the_cache |
| REL-17 | A FETCH gets what the cache has, and the publisher is asked for what is unknown | MUST | 9.1, 10.12.3 | 3.2, 7.1 | 11 | a_fetch_is_served_from_the_cache, the_publisher_fills_the_gaps_of_the_cache, a_fetch_gets_what_there_is |
| REL-18 | FILL_TIMEOUT limits how long a FETCH waits. 0: not at all | MUST | 10.2.5 | 9.20.5 | 11 | a_fetch_does_not_wait_for_ever |
| REL-19 | A relay that receives GOAWAY makes no new requests there | SHOULD | 9.5.1 | 9.2 | 11 | a_publisher_that_goes_away_gets_no_new_subscriptions |

## Unknown values

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| UNK-1 | An unknown error code, in any place, counts as INTERNAL_ERROR | MUST | 14 | 13 | 1 | unknown_codes_count_as_internal_error |
| UNK-2 | An unknown code in REQUEST_ERROR or PUBLISH_DONE never closes the session | MUST | 14 | 13 | 3 | unknown_codes_do_not_close_the_session |
| UNK-3 | A reserved value `0x7F * N + 0x9D` is treated like any unknown value of its kind | MUST | 14 | 13 | 1 | setup_options, bad_parameters, every_message_has_a_vector, bad_subgroup_objects, unknown_codes_count_as_internal_error |

## Notes

1. **PUBLISH_OK at draft 18.** The table of message types in section 10 still lists `0x1E`. Section 10.5 and the change log say that
   PUBLISH is answered by REQUEST_OK, and that PUBLISH_OK is only a short name for it. We follow those, as moxygen does.
2. **MAX_REQUEST_UPDATES.** A value of 0 is not "none allowed" but "no limit", so it protects nothing.
   Whatever the peer says, we send no more updates than we would take ourselves: 16, unless the application says something else. That
   is our limit at draft 18 too, which does not have the option: there we stop reading the request. Nor do we read on while the peer
   leaves more than 256 KiB of our answers unread. If the request is our own PUBLISH, we reset it with TOO_FAR_BEHIND instead. Tests:
   `updates_of_our_own`, `updates_that_wait_at_draft_18`, `answers_that_the_peer_does_not_read`, `a_subscriber_that_does_not_read`.
3. **Not built:** 0-RTT, session-level tracks, and the cache for authorization tokens. We say so with MAX_AUTH_TOKEN_CACHE_SIZE 0, which
   is the default, and a peer that uses it all the same is refused (REQ-5). Rules that only bind the application, as how to choose names
   or groups, are not in the tables.
4. **End of a FETCH at draft 18.** The draft contradicts itself on whether it is inclusive. We follow the definition of the field, as
   moxygen does.
5. **IDs of an End of Range.** The drafts do not say clearly whether they are absolute or deltas. We take them as absolute, as moxygen
   does. QUICHE uses deltas. This has to be settled by tests with other implementations.
6. **TRACK_NAMESPACE_PREFIX at draft 18.** Section 10.2.14 puts no length before the namespace, and neither do we. moxygen writes one at
   18, so the two do not understand each other here.
7. **Properties of an object.** The drafts set no limit for their length, but they must be in memory before the object can be used. We
   take 64 KiB, which is a setting, `max_object_properties`; above that we close with INTERNAL_ERROR. Tests:
   `properties_of_an_object_have_a_limit`, `a_limit_for_the_properties_of_an_object`.
8. **Streams before the end of the setup.** We keep 100 of them, as moxygen does for data streams, and stop reading when they hold too many
   bytes. A stream above that number is reset with EXCESSIVE_LOAD, at 18 a data stream too, although 18 mentions only bidirectional ones.
   moxygen closes the session.
9. **After PUBLISH_DONE.** We wait for missing streams for 2 seconds, or for the larger delivery timeout of the track if that is longer, but
   for at most 30 seconds; all three can be changed. After that, no new stream is taken, but those that are open go on until they end. With
   a shared alias, nobody can tell which streams PUBLISH_DONE counts, so there the time alone decides.
10. **Equal priorities.** The drafts leave the order open. We let such requests take turns, for credit of the peer and for the room in our
    buffers. How the transport shares its bandwidth among them is up to the transport.
11. **Updates of range filters.** The draft leaves open what "it" is that a parameter replaces or removes. A parameter without a value
    has no SetID, so it can only mean all filters of its type. We take the other case in the same way: the new filters of a type
    replace all old ones of that type, in every set.
12. **Filters towards the publisher.** The relay asks for all objects, and filters on the way to the subscriber. So its cache has no holes,
    and one subscription serves everybody. It does not save traffic between the relay and the publisher.
13. **Several publishers.** The relay subscribes to the one with the longest namespace, and among equals to the last. If that one refuses
    or goes away, the next one is asked. moxygen does the same. Two publishers that both send with PUBLISH are not joined either:
    the last one has the track, or the first one with `PublisherPolicy::FirstWins`, which refuses the others as 7.3 allows. So with
    `FirstWins`, only publishers of a namespace are left that the relay accepts and does not join.
