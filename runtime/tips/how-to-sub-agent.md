# How to Launch & Orchestrate Sub-Agents (`asub`, Pipes, Maildir & `anix fork`)

Use the built-in `asub` CLI (already on `$PATH`) for clean, single-command sub-agents. `asub` automatically inherits your active agent script (`$ANIX_AGENT`), config, `provider/model`, and approval policy, streams live status to the TUI, and returns clean output on `stdout`.

## Quick Recipes (`asub`)

- **Fresh one-shot sub-agent (no context bloat — best for independent tasks)**:
  ```sh
  asub "Check the current date and git status, return a 2-line summary"
  ```
- **Context-inheriting sub-agent (`--fork` auto-forks `$ANIX_WAL` @ `$ANIX_LEAF` and cleans up)**:
  ```sh
  asub --fork "Based on our discussion, audit src/config.rs for edge cases"
  ```
- **Parallel sub-agents (standard POSIX `&` + `wait`)**:
  ```sh
  asub "Audit crates/anix-core/" > /tmp/a.out & p1=$!
  asub "Audit crates/anix-providers/" > /tmp/b.out & p2=$!
  wait "$p1" "$p2"
  cat /tmp/a.out /tmp/b.out
  ```
- **Async background sub-agent (returns immediately; wakes your `$ANIX_INBOX` when done)**:
  ```sh
  asub --async --fork "Run the full test suite and summarize any failures"
  ```
- **Override agent, model, working directory, or pure-text mode**:
  ```sh
  asub -a reviewer -m ds/deepseek-chat "Review git diff HEAD~1"
  git diff HEAD~1 | asub --shell none "Summarize these changes in 3 bullets"
  ```

## Advanced Low-Level Primitives

For custom scripts, pipelines, or persistent worker daemons you can invoke `*.agent` executables and `anix` directly:
- **Direct pipeline**: `git diff HEAD~1 | ./reviewer.agent -q | ./translator.agent -q > review_en.md`
- **Manual Tree WAL fork**: `anix fork "$ANIX_WAL" --leaf "$ANIX_LEAF" -o /tmp/branch.wal.jsonl` then `"$ANIX_AGENT" -q -c /tmp/branch.wal.jsonl "Explore approach A"`
- **Persistent worker RPC**: `reply=$(anix send /tmp/worker-inbox --wait --timeout 60 "Run tests")`

## Notes
- Introspection variables (`$ANIX_INBOX`, `$ANIX_WAL`, `$ANIX_LEAF`, `$ANIX_AGENT`, `$ANIX_SELF_CONFIG`, `$ANIX_SELF_MODEL`, `$ANIX_SELF_SHELL`) are **read-only** — child `anix` processes never read them implicitly as CLI flags.
- Attach `--trace-fd=3 3> /tmp/child.trace.jsonl` when debugging nested runs; `ppid` links parent and child automatically.
