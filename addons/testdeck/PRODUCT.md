# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

The add-on is a native Windows program, not a web page: Toolboks runs it headless with egui 0.37, and the add-on SDK tessellates each frame and sends the meshes to the host window. The recorded value is `web` only because the layout is designed and prototyped as HTML; every screen must be buildable with egui panels, labels, buttons, flat rectangles, lines and text.

## Users

One owner on one Windows PC (32 logical threads, 64 GB RAM). The owner runs a team of AI coding agents in parallel worktrees; the agents start jest runs, type checks, builds and full check "gates" through scripts (`jt.sh`, `heavy.sh`, `gate.sh`, `rdb-lock.sh`). The owner glances at Testdeck while working on the same PC, mostly to answer: is the PC busy with tests, why is a job waiting, and is something stuck.

## Product Purpose

Testdeck is the machine-wide test queue. Every heavy test job on the PC asks its broker (HTTP on 127.0.0.1:47123) for a turn; Testdeck decides how many jobs run at once and how many jest workers each gets, so the PC stays usable and tests finish fast. Success: the CPU is used when the PC is free, the owner's own work stays smooth, and any waiting or stuck job explains itself.

## Positioning

It schedules by the real load of one PC across many agents' worktrees, and it knows the four local MySQL test lanes (A to D) that real-database jest runs need.

## Operating Context

- Lives inside the Toolboks host: the host shell, sidebar, fonts (Segoe UI, Consolas) and colour tokens come from `toolboks_shared::ui`; the add-on names its pages and draws each one.
- Jobs have a kind (`jest`, `tsc`, `build`, `gate`), a requester (an agent worktree name such as `wB470`), a command, a ticket number and, for real-database runs, a lane.
- Real-database lanes A to D each run their own mysqld on fixed ports; lanes start on demand and stop when idle.
- Agents also read `/status`, so any reason shown in the UI must be plain text the broker can send too.

## Capabilities and Constraints

- Owner decisions (2026-11-29): one big release (1.0.0) carries the full redesign together with the new process model, admission by load and the DB lanes view.
- Four pages: Overview, DB lanes, Cleanup (leftovers, orphans, jest folders), Settings (with AI setup). History and Agents were not used and are gone.
- The scripts agents run belong to the claude-team-setup repository. The add-on writes nothing under `~/.claude`.
- Keep a thin ribbon of recently finished jobs; drop the slot timeline.
- Leftover processes after a job: shown, killed only on request; automatic kill is an opt-in setting.
- Keep the result cache and show its hit rate.
- `jt-*` run folders older than one day are cleaned automatically.
- Lanes start on demand and are pre-warmed when a real-database job is queued.
- Repaint only on change; no spinners or animation that redraws every frame (the add-on's own CPU must stay under 2% of one core).

## Product Principles

1. Every number explains a decision: show cores and GB, never a percent of 32 threads.
2. A waiting or idle job always says why, in words an agent can also read.
3. The owner's PC comes first; tests use what is free.
4. Dense and calm: many jobs fit on one screen without scrolling.

## Accessibility & Inclusion

No product-specific requirement established. State is never shown by colour alone: every coloured state also has a word.
