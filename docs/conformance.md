# Conformance table

Which rules of [draft 18](rfc/draft-ietf-moq-transport-18.txt) and [draft 22](rfc/draft-ietf-moq-transport-22.txt) the library follows,
and which test shows it. Each phase of the work adds the rules of its own area. So far: setup and framing.

- **Rule** is a summary in our own words. The text of the draft decides.
- **Level**: `MUST` and `SHOULD` stand also for their negative forms. Where a draft states a format or an action without such a word, it is `MUST`. A `MAY` is listed only if we have to cope with a peer that uses it.
- **18** and **22** are the sections of the drafts. `-` means that the rule does not exist there.
- **Phase** is when it is built. **Test** is the name of the test, or the reason why there is none. Empty: not written yet.
- "Close X" means: close the session with the code X. Where a draft names no code, the rule says so and gives our choice.

## Session establishment

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| EST-1 | Over QUIC, the DATAGRAM extension is negotiated | MUST | 3.1 | 6.2 | 5 | |
| EST-2 | The version is chosen by ALPN: `moqt-18`, `moqt-22` | MUST | 3.1 | 6.2 | 1, 5 | |
| EST-3 | Over WebTransport, the version is offered in `WT-Available-Protocols` | MUST | 3.1.3 | 6.2.1 | 9 | |
| EST-4 | Over WebTransport, the `moqt` URI becomes an `https` URI for the CONNECT request | MUST | 3.1.3 | 6.2.1 | 9 | |

## Control streams

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| CTL-1 | Each side opens one unidirectional control stream, and SETUP is the first message on it | MUST | 3.3 | 6.3 | 2 | |
| CTL-2 | A control stream stays open as long as the session. If the peer ends it: close PROTOCOL_VIOLATION | MUST | 3.3 | 6.3 | 2 | |
| CTL-3 | Request and data streams that arrive before setup is complete are buffered | SHOULD | 3.3 | 6.3 | 2 | |
| CTL-4 | A peer that does not buffer may reset such streams: at 18 only bidirectional ones, at 22 both kinds | MAY | 3.3 | 6.3 | 2 | |
| CTL-5 | A peer may send other control messages right after its SETUP, without waiting for ours | MAY | 10.3 | 9.1 | 2 | |
| CTL-6 | Parameters that need negotiation are not sent before the peer's SETUP arrived | SHOULD | 3.3 | 6.3 | 2 | |

## Stream and datagram types

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| TYP-1 | A unidirectional stream starts with its type: SETUP `0x2F00`, FETCH_HEADER `0x05`, SUBGROUP_HEADER `0b0XX1XXXX`, PADDING `0x132B3E28` | MUST | 3.4 | 6.4.1 | 1 | |
| TYP-2 | An unknown stream type closes the session. No code is named; we use PROTOCOL_VIOLATION | MUST | 3.4 | 6.4.1 | 2 | |
| TYP-3 | A bidirectional stream starts with one of the seven request messages. Anything else: close PROTOCOL_VIOLATION | MUST | 3.3 | 6.3 | 2 | |
| TYP-4 | A datagram starts with its type. An unknown one closes the session. No code is named; we use PROTOCOL_VIOLATION | MUST | 11 | 11 | 3 | |
| TYP-5 | Everything received on a padding stream or in a padding datagram (`0x132B3E29`) is discarded | MUST | 11.5 | 11.5 | 2 | |
| TYP-6 | Padding that we send is all zeros | MUST | 11.5 | 11.5 | 1 | |
| TYP-7 | Either side may cancel a padding stream at any time, with no effect on the session | MAY | 11.5.1 | 11.5.1 | 2 | |

## Integers and common structures

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| INT-1 | The leading one bits of the first byte give the length, 1 to 9 bytes. All 64-bit values can be encoded | MUST | 1.4.1 | 8.1 | 1 | |
| INT-2 | An encoding longer than needed is valid | MUST | 1.4.1 | 8.1 | 1 | |
| KVP-1 | A Key-Value-Pair holds its type as the difference to the previous type, or to 0 for the first | MUST | 1.4.3 | 8.3 | 1 | |
| KVP-2 | A type that would pass 2^64 - 1 is not sent. If received: close PROTOCOL_VIOLATION | MUST | 1.4.3 | 8.3 | 1 | |
| KVP-3 | An even type has one integer as its value, an odd type a length and that many bytes | MUST | 1.4.3 | 8.3 | 1 | |
| KVP-4 | A value longer than 2^16 - 1 bytes: close PROTOCOL_VIOLATION | MUST | 1.4.3 | 8.3 | 1 | |
| KVP-5 | A known type with a value of the wrong form: close KEY_VALUE_FORMATTING_ERROR | MUST | 1.4.3 | 8.3 | 1 | |
| RSN-1 | A reason phrase longer than 1024 bytes: close PROTOCOL_VIOLATION | MUST | 1.4.4 | 8.5 | 1 | |
| RSN-2 | A reason phrase is UTF-8. No reaction to other bytes is named; we keep the session | MUST | 1.4.4 | 8.5 | 1 | |
| NAM-1 | An empty field in a track namespace: close PROTOCOL_VIOLATION | MUST | 2.4.1 | 8.7 | 1 | |
| NAM-2 | More than 32 fields in a track namespace: close PROTOCOL_VIOLATION | MUST | 2.4.1 | 8.7 | 1 | |
| NAM-3 | A track namespace or full track name longer than 4,096 bytes: close PROTOCOL_VIOLATION | MUST | 2.4.1 | 8.7 | 1 | |

## Control messages

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| MSG-1 | A message is a type (integer), a length (16 bits) and a body | MUST | 10 | 9 | 1 | |
| MSG-2 | The length does not match the body: close PROTOCOL_VIOLATION | MUST | 10 | 9 | 1 | |
| MSG-3 | An unknown message type closes the session. No code is named; we use PROTOCOL_VIOLATION | MUST | 10 | 9 | 1 | |
| MSG-4 | Requests are the first message on a request stream; the table in the draft says which stream each message belongs to | MUST | 10 | 9 | 2 | |
| MSG-5 | PUBLISH_STATE_NOTIFY `0x22` exists only at 22; at 18 it is an unknown type | MUST | - | 9 | 1 | |
| MSG-6 | PUBLISH_OK is a REQUEST_OK (`0x7`), never `0x1E` (see note 1) | MUST | 10.5 | 9.3 | 1 | |
| PAR-1 | Parameters are sent in ascending order of type, each type as the difference to the previous one | MUST | 10.2 | 9.20 | 1 | |
| PAR-2 | A type that would pass 2^64 - 1: close PROTOCOL_VIOLATION | MUST | 10.2 | 9.20 | 1 | |
| PAR-3 | An unknown parameter: close PROTOCOL_VIOLATION | MUST | 10.2 | 9.20 | 1 | |
| PAR-4 | A parameter in a message that does not allow it: close PROTOCOL_VIOLATION | MUST | 10.2.1 | 9.20.1 | 1 | |
| PAR-5 | We never repeat a parameter, unless its definition allows it | MUST | 10.2 | 9.20 | 1 | |
| PAR-6 | A parameter repeated by the peer against its definition: close PROTOCOL_VIOLATION | SHOULD | 10.2 | 9.20 | 1 | |
| PAR-7 | A control message is at most 2^16 - 1 bytes long. A longer one is refused before it is sent | MUST | 10.2 | 9.20 | 1 | |

## SETUP

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| SET-1 | Setup options are Key-Value-Pairs that fill the whole message | MUST | 10.3 | 9.1 | 1 | |
| SET-2 | An unknown option is ignored, also when it is repeated | MUST | 10.3 | 9.1 | 1 | |
| SET-3 | We never repeat an option, unless its definition allows it | MUST | 10.3 | 9.1 | 1 | |
| SET-4 | SETUP contains every option that the version requires | MUST | 3.2 | 6.3.2 | 2 | |
| SET-5 | AUTHORITY is sent only by a client and only over QUIC, with the authority of the URI | MUST | 10.3.1.1 | 9.1.1 | 2, 5 | |
| SET-6 | AUTHORITY from a server, over WebTransport, or not supported by us: close INVALID_AUTHORITY | MUST | 10.3.1.1 | 9.1.1 | 2 | |
| SET-7 | AUTHORITY that is no valid authority: close MALFORMED_AUTHORITY | MUST | 10.3.1.1 | 9.1.1 | 2 | |
| SET-8 | PATH is sent only by a client and only over QUIC, with the path of the URI and `?` and the query, if any | MUST | 10.3.1.2 | 9.1.2 | 2, 5 | |
| SET-9 | PATH from a server, over WebTransport, or not supported by us: close INVALID_PATH | MUST | 10.3.1.2 | 9.1.2 | 2 | |
| SET-10 | PATH that is no valid path: close MALFORMED_PATH | MUST | 10.3.1.2 | 9.1.2 | 2 | |
| SET-11 | No MAX_AUTH_TOKEN_CACHE_SIZE means 0: the peer may not use token aliases. We do not send it | MUST | 10.3.1.3 | 9.1.3 | 2 | |
| SET-12 | A token in SETUP that wants to register but does not fit the cache is used by value; the session goes on | MUST | 10.3.1.4 | 9.1.4 | 2 | |
| SET-13 | A server that gets a token with DELETE or USE_ALIAS in SETUP: close PROTOCOL_VIOLATION | MUST | 10.2.2 | 9.1.4 | 2 | |
| SET-14 | A token that cannot be decoded: close KEY_VALUE_FORMATTING_ERROR | MUST | 10.2.2 | 8.9 | 1 | |
| SET-15 | MOQT_IMPLEMENTATION is sent with name and version, unless it is turned off | SHOULD | 10.3.1.5 | 9.1.5 | 2 | |
| SET-16 | No MAX_FILTER_RANGES means 0: the peer may not send range filters, and a request with one gets REQUEST_ERROR with INVALID_FILTER. We do not send it until phase 11 | MUST | - | 9.1.6 | 3 | |
| SET-17 | MAX_REQUEST_UPDATES: missing and 0 both mean no limit. We send a value above 0 (see note 2) | MUST | - | 9.1.7 | 2 | |
| SET-18 | We keep to the peer's MAX_REQUEST_UPDATES on each request stream | MUST | - | 9.1.7 | 3 | |
| SET-19 | More updates than we allow on one stream: close TOO_MANY_REQUEST_UPDATES | MUST | - | 9.1.7 | 3 | |

## Request ID

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| RID-1 | A client uses 0, 2, 4 and so on, a server 1, 3, 5. Each request takes the next one, REQUEST_UPDATE too | MUST | 10.1 | 6.4.2.1 | 3 | |
| RID-2 | An ID of the wrong parity, or one used before: close INVALID_REQUEST_ID | MUST | 10.1 | 6.4.2.1 | 3 | |

## GOAWAY and closing

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| GOA-1 | A client sends GOAWAY only with an empty URI. A server that gets one with a URI: close PROTOCOL_VIOLATION | MUST | 10.4 | 9.2 | 2 | |
| GOA-2 | A URI longer than 8,192 bytes: close PROTOCOL_VIOLATION | MUST | 10.4 | 9.2 | 1 | |
| GOA-3 | A second GOAWAY on the same stream: close PROTOCOL_VIOLATION | MUST | 10.4 | 9.2 | 2, 6 | |
| GOA-4 | After a GOAWAY on the control stream, the receiver starts no new requests | SHOULD | 10.4 | 9.2 | 2 | |
| GOA-5 | The sender closes with GOAWAY_TIMEOUT if requests are still open after its timeout | MUST | 10.4 | 9.2 | 2 | |
| GOA-6 | On a request stream, the sender resets the stream with GOING_AWAY after its timeout | SHOULD | 10.4 | 9.2 | 6 | |
| GOA-7 | On the control stream, GOAWAY holds a Request ID at 18, and none at 22 | MUST | 10.4 | 9.2 | 1 | |
| GOA-8 | That Request ID has the wrong parity: close INVALID_REQUEST_ID | MUST | 10.4 | - | 2 | |
| GOA-9 | Requests at or above that Request ID, and later ones, get REQUEST_ERROR with GOING_AWAY | MUST | 10.4 | - | 3 | |
| END-1 | The session is closed with a code that fits the reason | SHOULD | 3.5 | 12.2 | 2 | |

## Unknown values

| ID | Rule | Level | 18 | 22 | Phase | Test |
| --- | --- | --- | --- | --- | --- | --- |
| UNK-1 | An unknown error code, in any place, counts as INTERNAL_ERROR | MUST | 14 | 13 | 1 | |
| UNK-2 | An unknown code in REQUEST_ERROR or PUBLISH_DONE never closes the session | MUST | 14 | 13 | 3 | |
| UNK-3 | A reserved value `0x7F * N + 0x9D` is treated like any unknown value of its kind | MUST | 14 | 13 | 1 | |

## Notes

1. **PUBLISH_OK at draft 18.** The table of message types in section 10 still lists `0x1E`. Section 10.5 and the change log say that
   PUBLISH is answered by REQUEST_OK, and that PUBLISH_OK is only a short name for it. We follow those, as moxygen does.
2. **MAX_REQUEST_UPDATES.** A value of 0 is not "none allowed" but "no limit", so it protects nothing.
3. **Not covered yet:** the rules for `.session` and other reserved namespaces, 0-RTT, session migration, and the token cache.
