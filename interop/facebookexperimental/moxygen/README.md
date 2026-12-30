# Interop with moxygen

| File | What it is |
| --- | --- |
| `REVISION` | the commit of moxygen. It names the commits of folly, fizz, wangle, mvfst and proxygen |
| `build.sh` | builds the programs into `target/interop/moxygen` |
| `chat.patch` | what it changes in `moqchatclient` before that |
| `moxygen_test.rs` | the tests |

| Program | What the tests use it for |
| --- | --- |
| `moqrelayserver` | between two sessions of ours, also at different drafts, on different transports and with many subscribers. Late ones get the past from its cache, and what that does not have it fetches from us. It passes on our namespaces, and offers our tracks to whoever has asked for them with SUBSCRIBE_TRACKS |
| `moqdateserver` | publishes to the relay, and to a forwarder of ours |
| `moqtextclient` | subscribes to us, several at once to one forwarder, with filters, timeouts, a token and fills, fetches, and asks for all tracks of a namespace |
| `moqchatclient` | chats with our example, directly and through the relay |
| `moqtest_server` | publishes to us tracks with streams, datagrams, gaps, priorities and properties, and answers FETCH, fills and TRACK_STATUS |
| `moqtest_client` | subscribes to the same tracks of ours, joins them in the middle or fetches them, and checks each object and each header |
| `moqtest_publisher` | connects to us and offers these tracks with PUBLISH |
| `moq_interop_client` | connects to us as if we were a relay, publishes namespaces and subscribes to them |

`build.sh` needs git, CMake, Ninja, a C++20 compiler and some libraries. moxygen has a script that
installs them, for Linux and macOS:

    interop/facebookexperimental/moxygen/build.sh fetch
    target/interop/src/moxygen/standalone/install-system-deps.sh
    interop/facebookexperimental/moxygen/build.sh

Built with GCC 11, `moqchatclient` crashes right after its first request has been answered. The likely
cause is a fault of GCC, which destroys some temporary values of a coroutine twice, among them structs with
strings (GCC bugs 98401 and 107288). `chat.patch` makes these values outside of the coroutines, and
changes nothing else. Built with Clang, the program does not crash.

Where moxygen does something else than we expect, the tests go around it:

| What | Where |
| --- | --- |
| If a range ends with a whole group in the middle of the track, `moqtest_client` wants the next group in FETCH_OK | such a range is left out |
| `moqtextclient` waits for ever if the end of a FETCH comes together with the last object | our stream ends a little later |
| The relay loses the last object for some subscribers if PUBLISH_DONE overtakes it | PUBLISH_DONE comes a little later |
| The relay forgets that an object was a datagram if a FETCH brings it in two pieces | the subgroup is not compared |
| As the publisher, moxygen closes the session after a GOAWAY for one request | a test says so |
| At draft 18, moxygen puts a length in front of TRACK_NAMESPACE_PREFIX. The draft and QUICHE do not, and nor do we | the prefix changes only at draft 22 |
| Over WebTransport, `moqchatclient` stops our control stream before it closes the session, and we say that this is against the draft | a test expects that |
| With `--publish`, `moqtextclient` does not end before the session does | we close the session |

moxygen does not have PUBLISH_STATE_NOTIFY.

With a certificate of its own, `moqdateserver` ignores `--versions` and offers only draft 16. So the
tests use it only as a publisher that connects to the relay.
