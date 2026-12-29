# Interop with moxygen

| File | What it is |
| --- | --- |
| `REVISION` | the commit of moxygen. It names the commits of folly, fizz, wangle, mvfst and proxygen |
| `build.sh` | builds the programs into `target/interop/moxygen` |
| `moxygen_test.rs` | the tests |

| Program | What the tests use it for |
| --- | --- |
| `moqrelayserver` | between two sessions of ours, also at different drafts, on different transports and with many subscribers |
| `moqdateserver` | publishes to the relay |
| `moqtextclient` | subscribes to us, with filters, timeouts and a token |
| `moqtest_server` | publishes to us tracks with streams, datagrams, gaps, priorities and properties |
| `moqtest_client` | subscribes to the same tracks of ours, and checks each object and each header |
| `moqtest_publisher` | connects to us and offers these tracks with PUBLISH |

`build.sh` needs git, CMake, Ninja, a C++20 compiler and some libraries. moxygen has a script that
installs them, for Linux and macOS:

    interop/facebookexperimental/moxygen/build.sh fetch
    target/interop/src/moxygen/standalone/install-system-deps.sh
    interop/facebookexperimental/moxygen/build.sh

With a certificate of its own, `moqdateserver` ignores `--versions` and offers only draft 16. So the
tests use it only as a publisher that connects to the relay.
