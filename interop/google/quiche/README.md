# Interop with Google's QUICHE

QUICHE's own tools speak MoQT only over WebTransport. So `raw_moqt_bin.cc` puts its `MoqtSession`
on `QuicGenericSession`, which is plain QUIC. It is a server or a client, and each can publish and
subscribe: `raw_moqt --help`.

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
with some of FETCH as in draft 18. A Location Filter looks different at draft 18. So we refuse a
SUBSCRIBE of QUICHE that has one there, which is a test, and the other tests at draft 18 do without.
