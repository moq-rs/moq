# Interop with moxygen

| File | What it is |
| --- | --- |
| `REVISION` | the commit of moxygen. It names the commits of folly, fizz, wangle, mvfst and proxygen |
| `build.sh` | builds the programs into `target/interop/moxygen` |
| `moxygen_test.rs` | the tests |

| Program | What the tests use it for |
| --- | --- |
| `moqrelayserver` | between two sessions of ours, also at different drafts, on different transports and with many subscribers. Late ones get the past from its cache, and what that does not have it fetches from us |
| `moqdateserver` | publishes to the relay |
| `moqtextclient` | subscribes to us, with filters, timeouts, a token and fills, and fetches |
| `moqtest_server` | publishes to us tracks with streams, datagrams, gaps, priorities and properties, and answers FETCH, fills and TRACK_STATUS |
| `moqtest_client` | subscribes to the same tracks of ours, joins them in the middle or fetches them, and checks each object and each header |
| `moqtest_publisher` | connects to us and offers these tracks with PUBLISH |

`build.sh` needs git, CMake, Ninja, a C++20 compiler and some libraries. moxygen has a script that
installs them, for Linux and macOS:

    interop/facebookexperimental/moxygen/build.sh fetch
    target/interop/src/moxygen/standalone/install-system-deps.sh
    interop/facebookexperimental/moxygen/build.sh

Where moxygen does something else than we expect, the tests go around it:

| What | Where |
| --- | --- |
| If a range ends with a whole group in the middle of the track, `moqtest_client` wants the next group in FETCH_OK | such a range is left out |
| `moqtextclient` waits for ever if the end of a FETCH comes together with the last object | our stream ends a little later |
| The relay loses the last object for some subscribers if PUBLISH_DONE overtakes it | PUBLISH_DONE comes a little later |
| The relay forgets that an object was a datagram if a FETCH brings it in two pieces | the subgroup is not compared |
| As the publisher, moxygen closes the session after a GOAWAY for one request | a test says so |

moxygen does not have PUBLISH_STATE_NOTIFY.

With a certificate of its own, `moqdateserver` ignores `--versions` and offers only draft 16. So the
tests use it only as a publisher that connects to the relay.
