# T3 Code build

From the repository root, use **one** of these commands:

```sh
./patches/t3-code/build.sh            # test and build target/t3-code/release/bash-harness
./patches/t3-code/build.sh --install  # also replace ~/.local/bin/bash-harness atomically
```

The script copies the current sources and tests (including local edits) into a temporary directory under `target/t3-code`, applies the Git patches here, then runs the release tests and build. A failed patch, test or build stops installation. The original sources and the normal `target/release` build are untouched. Existing processes keep running their original binary.

Each patch includes its own regression test and can be removed independently:

- [mcp.patch](mcp.patch) accepts a stdio server list containing `t3-code` when its command matches the launch environment's `T3_ACP_MCP_NODE`. The harness ignores the list, never launches its entries and leaves T3's separate Bash bridge available. Remove this patch when T3 stops sending unadvertised MCP transports.
- [cursors.patch](cursors.patch) suppresses `cursor_update` during prompts, replay and compaction for `info.name: "t3-code"` without `capabilities.session.rewind`. The stored cursors are unchanged. T3 builds advertising rewind still receive them. Remove this patch when T3 handles or ignores cursor updates instead of showing them as tool calls.

To retire a workaround, delete its `.patch` file and rebuild. Once neither is needed, use the [normal build](../../README.md#run).
