# Interop with moxygen

| File | What it is |
| --- | --- |
| `REVISION` | the commit of moxygen. It names the commits of folly, fizz, wangle, mvfst and proxygen |
| `build.sh` | builds the programs into `target/interop/moxygen` |
| `moxygen_test.rs` | the tests |

The programs are `moqrelayserver`, `moqdateserver`, `moqtextclient` and `moqtest_server`.

`build.sh` needs git, CMake, Ninja, a C++20 compiler and some libraries. moxygen has a script that
installs them, for Linux and macOS:

    interop/facebookexperimental/moxygen/build.sh fetch
    target/interop/src/moxygen/standalone/install-system-deps.sh
    interop/facebookexperimental/moxygen/build.sh

With a certificate of its own, `moqdateserver` ignores `--versions` and offers only draft 16. So the
tests use it only as a publisher that connects to the relay.
