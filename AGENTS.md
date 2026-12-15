# Notes for coding agents

- Keep the crate free of dependencies beyond the standard library and the system libraries on Windows and macOS. Declare the system APIs by hand.
- Use `unsafe` only to call the system in `src/wasapi/com.rs` and `src/coreaudio/ffi.rs`. Limit each block to one unsafe operation and explain why it's sound in a `// SAFETY:` comment above it. Update `docs/why-this-is-safe.md` whenever a block changes. Linux forbids `unsafe`.
- The Core Audio callback must take no locks, allocate no memory, and call only the queue.
- Keep Capta free of locks. Each capture runs on one thread that owns the connection or device. The `Capture` handle shares only a stop flag and a way to wake the thread (a cloned socket, a duplicate event handle, or the thread handle). If you must add locks, take them in a fixed order and release them before any blocking call or await.
- Check all data from the socket or the system before use. Return an error for a malformed reply. Don't panic or allocate memory based on an unchecked size from the server.
- Add a test for each change in behaviour. `src/pulse/tests.rs` runs the client against a fake server that replays responses recorded from pipewire-pulse (`tests/fixtures/`). For each new field or event, record a fixture from a real server if possible.
- `cargo test -- --ignored` records from the machine's audio system. CI runs it on Linux, macOS, and Windows with a tone playing through a loopback device.
- Use fictitious paths and names in tests, fixtures, examples, and docs. Replace real user and host names in recorded fixtures with `fixture-user` and `fixture-host`.
- Write commit subjects as plain sentences that describe the behaviour. See `git log` for examples. Commit messages are public, so explain what changed and why it matters to users.
- Write error details, docs, and comments as you would explain something to a colleague. Use the fewest plain words that keep the meaning. Use periods or commas between clauses instead of colons or semicolons. Write error details as lowercase phrases so callers can use them in their own sentences.
