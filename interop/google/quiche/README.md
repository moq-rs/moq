# Interop with Google's QUICHE

QUICHE's own programs need namespaces, which `moqt` does not have yet, and they speak MoQT only over
WebTransport. So `raw_moqt_bin.cc` is a small program around its `MoqtSession`. Over plain QUIC it
uses `QuicGenericSession`, and with `--web_transport` QUICHE's `MoqtServer` and `MoqtClient`. It is a
server or a client, and each can publish and subscribe: `raw_moqt --help`.

| File | What it is |
| --- | --- |
| `REVISION` | the commit of QUICHE |
| `raw_moqt_bin.cc` | the program. It goes to `quiche/quic/moqt/tools/` |
| `BUILD.patch` | its target, `//quiche:raw_moqt` |
| `build.sh` | builds it into `target/interop/quiche` |
| `quiche_test.rs` | the tests |

`build.sh` needs git, a C++20 compiler and [Bazelisk](https://github.com/bazelbuild/bazelisk).
On Linux it also needs `libicu-dev`.

**Drafts.** QUICHE accepts the names of drafts 18 and 22, but writes one format: that of draft 22,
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
