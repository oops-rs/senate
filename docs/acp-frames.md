# ACP terminal frames

These nine screens came from the production inline renderer in a 60 × 14
VT100 emulator. The test supplied synthetic events. No files were edited,
no shell tool ran and no real committee received these messages. The
emulator's text extraction omits colors and cursor movement. Trailing spaces
were trimmed. Elapsed seconds can differ between runs.

From the repository root, run the following command to reproduce them.

~~~sh
cargo test --locked -p senate-machine --lib acp::tui::frames::conversation_frames -- --exact --nocapture
~~~

The busy hint appears when a verified delivery has to wait. The thread,
sender and body appear only after a host turn starts. The permission screen
has no preselected action. Cancellation leaves the running tool unfinished.

### Conversation

```text
Seated as [reviewer]
senate acp Fixture · ask
Enter send · Ctrl-J newline · Esc cancel · /help

› Where do we parse the path?
  In src/path.rs, just before validation.
Done in 0s
────────────────────────────────────────────────────────────
› Ask the agent, or / for commands
● ready · Fixture · ask · [reviewer]
```

### Streaming Markdown

```text
senate acp Fixture · ask
Enter send · Ctrl-J newline · Esc cancel · /help

› Where do we parse the path?
  In src/path.rs, just before validation.
Done in 0s

› Handle 空路径 and add a test.
  Path validation
  • Check empty input
  • Preserve Unicode
────────────────────────────────────────────────────────────
› Enter queues · Esc cancels
◌ working 0s · Esc · Fixture · ask · [reviewer]
```

### Coding task

```text

› Handle 空路径 and add a test.
  Path validation
  • Check empty input
  • Preserve Unicode

    if path.is_empty() { return Err(Empty); }
✓ 1 · edit Guard empty paths
  src/path.rs
  + validate(path)?;
    parse(path)
────────────────────────────────────────────────────────────
› Enter queues · Esc cancels
◌ working 0s · Esc · Fixture · ask · [reviewer]
```

### Tool in progress

```text
  Path validation
  • Check empty input
  • Preserve Unicode

    if path.is_empty() { return Err(Empty); }
✓ 1 · edit Guard empty paths
  src/path.rs
  + validate(path)?;
    parse(path)
◌ run cargo test
  Running 12 tests
────────────────────────────────────────────────────────────
› Enter queues · Esc cancels
◌ working 0s · Esc · Fixture · ask · [reviewer]
```

### Senate push while busy

```text
  Path validation
  • Check empty input
  • Preserve Unicode

    if path.is_empty() { return Err(Empty); }
✓ 1 · edit Guard empty paths
  src/path.rs
  + validate(path)?;
    parse(path)
◌ run cargo test
  Running 12 tests
────────────────────────────────────────────────────────────
› Enter queues · Esc cancels
Senate waiting · ◌ working 0s · Esc · Fixture · ask · [revi…
```

### Permission

```text
  Path validation
  • Check empty input
  • Preserve Unicode

    if path.is_empty() { return Err(Empty); }
✓ 1 · edit Guard empty paths
  src/path.rs
  + validate(path)?;
    parse(path)
Permission · cargo test
  1. allow once · Run
  2. reject once · Skip
↑↓ Enter · Esc deny · 1–9 select
```

### Interrupted operation

```text
  • Preserve Unicode

    if path.is_empty() { return Err(Empty); }
✓ 1 · edit Guard empty paths
  src/path.rs
  + validate(path)?;
    parse(path)
✗ Not answered: cargo test (turn cancelled)
unfinished 2 · run cargo test
  Running 12 tests
Turn cancelled
────────────────────────────────────────────────────────────
› Ask the agent, or / for commands
Senate waiting · ● ready · Fixture · ask · [reviewer]
```

### Committee turn after admission

```text
✓ 1 · edit Guard empty paths
  src/path.rs
  + validate(path)?;
    parse(path)
✗ Not answered: cargo test (turn cancelled)
unfinished 2 · run cargo test
  Running 12 tests
Turn cancelled

⟵ Senate · demo #9 · [senator::lin]
│ Please check the empty path.
────────────────────────────────────────────────────────────
› Enter queues · Esc cancels
◌ working 0s · Esc · Fixture · ask · [reviewer]
```

### Long conversation

```text
› Review case 98
  Passed.
Done in 0s

› Review case 99
  Passed.
Done in 0s

› Review case 100
  Passed.
Done in 0s
────────────────────────────────────────────────────────────
› Ask the agent, or / for commands
● ready · Fixture · ask · [reviewer]
```
