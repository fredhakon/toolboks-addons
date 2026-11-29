# Testdeck design

How the Testdeck pages look and behave. Product context is in `../PRODUCT.md`.

## Platform

The add-on draws with egui 0.37, headless inside the Toolboks host: panels, labels, buttons, flat rectangles, lines
and text. Only Segoe UI (proportional) and Consolas (monospace) exist. No named font family, no glyph those fonts
lack, no spinner and no animation.

## Tokens

Colours, text sizes, card radius and padding come from `toolboks_shared::ui` through `src/ui/theme.rs`. A page never
writes a hex value.

- Text: `TEXT` for names and values, `TEXT2` for captions and help.
- State: `GREEN` good, `AMBER` waiting or needs a look, `RED` failed or destructive. Every coloured state also has a
  word.
- Kinds: `kind_color` (jest, build, tsc, gate, other). Machine rail: `JOBS`, `LANES`, `OTHER`.
- Numbers that change are monospace (`theme::mono`).

## Pages

Overview, DB lanes, Cleanup, Settings (`crate::PAGES`). Each page has its own heading and controls; only the broker
error is shared.

## Patterns

- Card (`theme::card`) for a section, tile (`theme::tile`) for a part inside a card.
- Dense job row: requester and kind, work with progress bar or wait reason, right-aligned figures (value over a
  caption), one button. Under 520 px the parts stack.
- Overview: main column plus a 330 px machine rail from 840 px; under that the rail follows the main column.
- Core squares: one per usable core in the colour of its user, then outlined squares for the cores kept for the owner;
  the legend names every user with its number.
- Ribbon: CPU load line of 30 minutes, one block per finished job (height and colour show the outcome, and the line
  under it names it), a mark where each running job started.
- DB lanes: one card per lane, two beside each other from 700 px.
- A figure that was not measured shows `-`, never zero. Data without a real source is left out.
- Clocks read `0:05`, `12:00`, `1:12:40`. RAM of a server reads `780 MB` or `1.2 GB`; job RAM is in GB.
- A button on a live page is read through a fixed id (`theme::clicked`). A destructive action on a running job asks
  once more; a stalled job is killed at once.

## Repaint

A frame is asked for on a state change and after a click, once a second while a job runs or waits or a lane starts,
and every 5 s (the lane poll) on an idle Overview or DB lanes page. A draw call reads only bounded lists: no database
query and no work that grows with history.
