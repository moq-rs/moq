# Interop with Google's QUICHE

These tests run `moqt` against the MOQT of [QUICHE](https://github.com/google/quiche), at drafts 18 and 22, over
plain QUIC and WebTransport. [How to run them](../../README.md#how-to-run-them) is the same for all peers.

## The programs

QUICHE's own programs speak MOQT only over WebTransport, and do little of it. Without another one, there
would be no test at all over plain QUIC, and none of datagrams, FETCH or TRACK_STATUS. So `raw_moqt_bin.cc` is
a small program around its `MoqtSession`. Over plain QUIC it uses `QuicGenericSession`, and with
`--web_transport` QUICHE's `MoqtServer` and `MoqtClient`. It is a server or a client, and each can
publish and subscribe, tracks and namespaces: `raw_moqt --help`.

Of QUICHE's own programs, the tests use two over WebTransport: `moqt_relay` between two sessions of
ours, and `moq_chat`, which chats with our example, directly and through both relays, QUICHE's and
ours.

Our relay also stands between two of the small programs, at the same draft or at different ones:
tracks in all modes, namespaces, TRACK_STATUS, and FETCH from the publisher and from the cache. Subscribers of
ours with range filters get only a part of QUICHE's track there, while QUICHE's own subscriber gets all of it.

## Build

`build.sh` needs git, a C++20 compiler and [Bazelisk](https://github.com/bazelbuild/bazelisk).
On Linux it also needs `libicu-dev`.

| File | What it is |
| --- | --- |
| `REVISION` | the commit of QUICHE |
| `raw_moqt_bin.cc` | the program. It goes to `quiche/quic/moqt/tools/` |
| `BUILD.patch` | its target, `//quiche:raw_moqt` |
| `build.sh` | builds it into `target/interop/quiche` |
| `quiche_test.rs` | the tests |

## Drafts

QUICHE accepts the names of drafts 18 and 22, but writes one format: that of draft 22,
with FETCH as in draft 18. So these messages do not work between us, and each has a test which says
that the session is closed:

| Message | At | What differs |
| --- | --- | --- |
| SUBSCRIBE with a Location Filter | 18 | the types of the filters. The other tests at 18 do without |
| GOAWAY | 18 | QUICHE leaves out the Request ID, and does not expect one |
| FETCH | 22 | QUICHE writes a Fetch Type and the locations, which are parameters at 22 |

FETCH is tested at draft 18, both ways. PUBLISH_STATE_NOTIFY is new in draft 22 and tested there,
and TRACK_STATUS at both. QUICHE knows the parameters of a fill, but sends none and does not take
the stream: the live track is complete all the same. It has no joining FETCH, so there is no fill at
draft 18.

## Differences

Where QUICHE does something else than we expect, the tests go around it:

| What | Where |
| --- | --- |
| It does not have SUBSCRIBE_TRACKS yet | a test sees the refusal |
| It knows the parameters of range filters, but does not say that it takes any | we send none, and a test sees that |
| Its application does not learn that we have ended our namespaces with a FIN, only that we have reset them | we reset them there. The FIN is tested the other way round |
| Over plain QUIC, it writes the codes of resets as WebTransport does it in HTTP/3 | the tests expect that |
