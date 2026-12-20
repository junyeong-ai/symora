# Daemon

One daemon serves every project of an installation over a Unix socket, so language-server sessions outlive a command. A process that cannot reach it runs in process with the same answers.

- **Working directory.** The daemon runs in its installation's directory, since a working directory marks a tree as in use. Resolve a relative path against the request's project root, never the process's own directory.
- **Wire types.** `wire.rs` types convert from and to `models::*` through explicit `From` impls, with paths as `String`; do not serialize a model directly. Client and daemon always come from the same build (`BUILD_ID`), so change a type outright, without a compatibility field.
- **Socket.** Never unlink the socket at shutdown or decide liveness from its path: a slow teardown would remove its successor's live socket. `claim_socket` settles a leftover under the lock, by connecting.
- **Stopping.** Drain before stopping servers (`DaemonServer::drain`), so a request in progress is answered rather than cancelled.
- **One command, one instance.** A command's requests are all answered by the daemon instance that answered its first, so a command that spans a restart fails instead of mixing two daemons' answers. Every method binds by default; exempt one in `methods::binds_to_instance` only where its answer is not the command's.
- **Deadline.** A request carries the caller's remaining budget, and waiting for admission or a server start spends it. No language or operation multiplier extends it. An index build runs on its own task: the budget bounds the answer, never the build.
- **Shared state.** One project's restart or eviction never touches another's and is refused while requests or a server start are active. Release the projects-map lock before awaiting a server's shutdown, or every other project waits. A caller that gives up on a pooled server start leaves the start to the other waiters.
