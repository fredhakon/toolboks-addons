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

Overview, DB lanes, Cleanup, Settings (`crate::PAGES`). Each page has its own heading (name, then one muted line of
what it is for) and controls; only the broker error is shared.

- Cleanup: three full-width cards (Leftovers, Orphans, Jest folders), one scroll area. A card with leftovers has a
  red border. Jest folders: total against the limit, a two-part bar (`CACHES`, then the dim `LANES` tone for run
  folders), the table, then the two automatic rules.
- Settings: cards in one to three columns of at least 300 px, AI setup in a 320 px column beside them from 940 px,
  else below. No Apply button: a change applies when the pointer is let go, a typed number when the entry ends.

## Patterns

- Card (`theme::card`) for a section, tile (`theme::tile`) for a part inside a card.
- Dense job row: requester and kind, work with progress bar or wait reason, right-aligned figures (value over a
  caption), one button. Under 520 px the parts stack.
- Overview: main column plus a 330 px machine rail from 840 px; under that the rail follows the main column.
- Core squares: one per usable core in the colour of its user, then outlined squares for the cores kept for the owner;
  the legend names every user with its number.
- Other programs card (rail, after RAM): muted header with `cores` and `GB` columns, then one line per group (name
  left, Consolas figures right): Claude, Codex, Other agents when running, the 4 largest programs by image name, then
  Everything else. Names and figures only, never a command line; the card is absent until the first read (every 5 s).
- Ribbon: CPU load line of 30 minutes, one block per finished job (height and colour show the outcome, and the line
  under it names it), a mark where each running job started.
- DB lanes: one card per lane, two beside each other from 700 px.
- Table (Cleanup): small muted header, rows between separators, fixed columns and one or two shared ones; numbers
  right-aligned. Under 720 px the header goes and the cells wrap.
- Setting: separator, name, control at the right edge (labelled by the name), small muted help line. A switch is a
  checkbox.
- Script state: a word in its colour (Present, Missing, Older than the broker, Not registered), the reason below.
- A queued job moves with its Up and Down buttons.
- A figure that was not measured shows `-`, never zero. Data without a real source is left out.
- Clocks read `0:05`, `12:00`, `1:12:40`. RAM of a server reads `780 MB` or `1.2 GB`; job RAM is in GB.
- A button on a live page is read through a fixed id (`theme::clicked`). A destructive action on a running job asks
  once more; a stalled job is killed at once.

## Repaint

A frame is asked for on a state change and after a click, once a second while a job runs or waits, a lane starts or a
background read is pending, every 5 s (the lane poll) on an idle Overview or DB lanes page, and on an idle Cleanup
page when its next scan is due. A draw call reads only bounded lists: no database query, no file scan and no work that
grows with history. Scans and sums run on their own thread; the page draws the finished result.
