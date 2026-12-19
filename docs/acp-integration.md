# ACP terminal integration

This integration starts at `5a9fa483` (B) and adapts the incremental reply
preview and bounded review behavior of `46c2a5f1` (A). Both started from
`4a1e0e89`. The upstream kernel and ACP dependencies are unchanged.

## What owns each decision

- Agentamer handles protocol events and session capabilities. Senate's
  existing approval broker still settles permissions. Keyboard input is
  checked against the request and visible choices from a flushed frame.
- The terminal owns pending prompts. A busy refusal restores the pending
  prompt. A cancelled or unsuccessful turn pauses subsequent prompts.
  Use `/resume-queue` to continue or `/clear-queue` to discard. Recall
  previous submissions with Up to edit them. These commands never cancel
  daemon-owned committee deliveries.
- The composer keeps visual-row checkpoints for unchanged parts of a draft.
  An edit invalidates positions starting at the previous grapheme, and a
  width change forces reflow.
- The live view retains a short preview of the open Markdown block. The
  completed block still uses the original renderer. PgUp and Ctrl-O inspect
  frozen views. Permission requests close review and take precedence.
- The transcript preserves the original accepted prompt plus B's byte
  boundary and origin. Fallback projects that boundary before truncation.
  The history reader preserves the original sequence of an interrupted
  tool, marks it failed, and ignores repeated starts or identical terminal
  results for one call within a turn. A new ACP search revision rebuilds
  stale indexes. Native transcript readers are unchanged.

## Studio comparison

The four arms ran serially in eight balanced rounds on an Apple M5 Ultra
with 96 GiB, macOS arm64 and Rust 1.100.1. Each snapshot had an independent
target. The workspace perf profile used opt-level s, LTO off, 16 codegen
units and debug assertions. An identical private test module drove the
renderer in each arm. These timings exclude transport, inference and
physical display refresh. A and B have different provisional rendering
semantics. The historical Linux measurements in acp-conversation.md refer
to B before integration.

| Median, µs | Original | A | B | Integrated |
| --- | ---: | ---: | ---: | ---: |
| Append one of 1,024 code lines | 101.52 | 2.38 | 5.92 | 2.50 |
| Insert or delete after the last code line | 188.00 | 1.42 | 5.79 | 1.42 |
| Same edit at 28 columns | 195.52 | 2.33 | 5.88 | 1.50 |
| Tail edit in a warm 128 KiB draft | 612.60 | 2,419.25 | 2,059.65 | 12.13 |
| Complete 112,000 bytes of tool text | 184.63 | 6.29 | 7.04 | 6.77 |
| Resize between 36 and 100 columns | 187.56 | 6.29 | 5.88 | 6.50 |
| Short turn | 3.58 | 4.42 | 3.79 | 4.54 |
| Complete Markdown document | 342.83 | 322.13 | 340.27 | 352.17 |
| Reopen 10,000 legacy rows and read the last 80 | 6,243.54 | 6,076.52 | 6,152.13 | 6,543.98 |

The long-draft measurement alternates insertion and deletion at the end.
It does not predict editing near the beginning or the first layout after
resize. A separate 96×24 PTY comparison used a real CLI, daemon and one
shared fake ACP executable. Eight processes per arm each ran five turns
before a two-second idle window. The integrated client emitted zero idle
bytes and had no measured CPU increment in those windows. Initial launch
in the first run was slower for all three candidates. The baseline had
already run during probe calibration, so these are not matched cold starts.

## Acceptance

On macOS the local OpenCode test used a loopback provider in both terminal
and line modes. It exercised streaming, strict resume and a refused tool.
Pi exercised a synthetic turn and strict load. The isolated agy round trip
used the repository's local gateway. No paid model response was evaluated.
Use the [controls](acp-migration.md#interactive-controls) and
[acceptance guide](acp-conversation.md#manual-acceptance) for manual review.
The [terminal snapshots](acp-frames.md) are synthetic.

Neither queue state nor a frozen review page survives a client exit. The
fallback reader cannot reconstruct a row cut by its 256 KiB tail limit.
The streaming preview can still differ from final complex Markdown.
Windows interactive behavior and physical keyboard layouts need separate
verification.
