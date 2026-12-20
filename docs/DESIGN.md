# Design

One design for every Ferrite front end: the web interface, the Windows and
macOS apps, and the Linux app to come. A screen built on any of them should
be recognisably the same product. This file is the reference; when a front
end and this file disagree, fix one of them in the same change.

## Principles

1. **The system first, then the screen.** Colours, sizes and spacing come
   from the tokens below. A new screen does not get a new colour, radius or
   font size. If a token is missing, add it here and to every front end.
2. **Only what the task needs.** A torrent client is a table that is looked
   at for seconds at a time. Every control on a screen has to earn its place;
   settings that are rarely touched live one level down (details dialog,
   Labels, Settings), not in the toolbar.
3. **The fiddly parts are solved once, properly.** Things that look small
   and are easy to get wrong have one implementation per front end, used
   everywhere: notifications, dialogs, keyboard handling, number formatting,
   selection, scrolling. Do not hand-roll a second variant for one screen.
4. **Flair is rationed.** Motion and decoration are used where they carry
   information (progress, a state change, something appearing) and nowhere
   else. No gradients, glows, or animation for its own sake.
5. **Fast is a feature.** The interface never waits on the engine and never
   makes it wait. No front end may add a dependency, font or asset that
   noticeably slows start-up; the web interface stays a few files with no
   build step.
6. **Nothing looks different without meaning it.** Same state, same colour
   and word everywhere. Same action, same name and place everywhere.

## Tokens

The values are the same in every front end. In the web interface they are
CSS variables in `crates/api/web/app.css`; in the native apps they are
`Theme` in `crates/ui/src/view.rs`.

### Colour

| Token | Dark | Light | Used for |
| --- | --- | --- | --- |
| `bg` | `#17181C` | `#FFFFFF` | the list, dialog bodies |
| `panel` | `#1E2026` | `#F4F5F7` | toolbar, sidebar, status bar, dialogs |
| `line` | white 6% | black 9% | hairlines, field borders |
| `hover` | white 5% | black 4% | row and button hover |
| `text` | `#E8E9ED` | `#1B1C20` | primary text |
| `dim` | `#9296A3` | `#60646F` | secondary text, captions, units |
| `accent` | `#F0683A` | `#E2551F` | the one primary action per view, selection, focus |
| `on-accent` | `#1B0E08` | `#1B0E08` | text on an accent fill |
| `blue` | `#4C9AFF` | `#1A62D4` | downloading |
| `green` | `#3FB970` | `#127A3E` | seeding, completed |
| `amber` | `#E0A53A` | `#8A5A00` | working on it: checking, metadata, moving; "needs restart" |
| `red` | `#F4666B` | `#C42B33` | errors, destructive actions |

Selection is `accent` at about 15% opacity. The accent is the orange of the
logo and is used sparingly: one filled button per view at most.

Every colour that is used for text reaches 4.5:1 on every surface it sits
on: `bg`, `panel`, a raised control and a selected row. That is why text on
the accent is the dark `on-accent` and not white (white on the orange is
about 3:1), and why the light theme's state colours are darker than they
would be as fills alone. Check a new or changed colour against all four
surfaces before using it.

State colours are never the only signal: a state is shown as its word
("Seeding", "Queued") in its colour, and the progress bar repeats the
colour.

### Type

One family: the system UI font (Segoe UI Variable on Windows, San Francisco
on macOS, the desktop's UI font on Linux). No bundled text fonts. The macOS
app draws Helvetica Neue for now, see [SHELLS.md](SHELLS.md).

| Token | Size | Used for |
| --- | --- | --- |
| text | 13 px native, 14 px web | everything by default |
| small | 12 px (12.5 px web) | captions, units, table headers, help text |
| title | 15–17 px native, 18 px web, semibold | dialog and page titles only; at least 1.25× the text size |

Numbers that change or line up in columns use tabular figures. Sizes are
binary (`MiB`, `GiB`) with three significant digits; rates add `/s`; an
empty cell beats `0 B/s`.

### Space and shape

| Token | Value |
| --- | --- |
| unit | 4 px; gaps and padding are multiples of it |
| cell padding | 12 px |
| row height | 38 px |
| toolbar height | 52 px |
| table header height | 34 px |
| status bar height | 30 px |
| control height | 32 px |
| radius | 8 px for controls and dialogs, half the height for chips and tags |
| borders | 1 px `line`; no shadows except under dialogs |

### Motion

- 120–180 ms, ease-out, for things that appear, disappear or change state.
- Progress and rates update in place; rows do not jump or fade on refresh.
- Honour the system "reduce motion" setting: with it on, changes are instant.
- Nothing loops or moves while the app is idle.

## Components

Each exists once per front end and is reused. The names are the ones used
in conversation and code review.

| Component | Rules |
| --- | --- |
| Toolbar | Add (the only filled button), then actions on the selection, then search, then RSS / Labels / Settings. When the window is narrow the button labels go first, the icons stay. Actions that need a selection are disabled, not hidden. |
| Filter chips | State filters with counts, always in the order All, Downloading, Seeding, Queued, Paused, Error. Category and tag filters sit to the right and only appear when there is something to filter by. On the desktop the same filters are a sidebar: status, then categories, then tags, each with its count; the category and tag sections only appear when there is something to filter by, and clicking the active one again shows everything. |
| Torrent table | Sortable columns; the name column takes the spare width and ellipsizes; numeric columns are right-aligned. Columns drop out in a fixed order as the window narrows, name and progress last. |
| Progress bar | A thin bar filled in the state colour, with the percentage beside it in the text colour; one decimal. Never text on top of the fill, where it cannot keep its contrast. |
| Status | The state's word in the state's colour; paused and queued in `dim`. An error shows what went wrong, ellipsized, in full on hover. |
| Icons | One set per front end, drawn as outlines in the text colour on a 16 px grid: the icon font in the native apps, the inline SVGs in `app.js` on the web. No emoji or Unicode symbols standing in for icons. A button that shows only its icon has its name as tooltip and accessible label. |
| Dialog | Title, content, actions bottom-right with the primary action last. Escape closes, Enter confirms. Destructive choices are an explicit checkbox, never the default. The button that removes or deletes is filled `red`, not `accent`. |
| Field | Label above, 32 px high. A change is saved when the field is left; failures are reported and the old value restored. Placeholder text says what an empty field means ("Default", "Unlimited"). On the desktop every field edits alike: a caret that goes where it is clicked, selection with Shift, by dragging and by double click (all of it), words with Ctrl, and cut, copy and paste. The selection is the accent at low opacity behind the text; a text longer than its field scrolls with the caret instead of being cut with an ellipsis. Tabbing into a field selects what is in it. |
| Notification | Short, bottom corner, stacks, disappears by itself; errors stay longer than confirmations. A dot in `red` or `green` says which it is. Never a modal for something that did not need a decision. On the desktop it takes the place of the status bar's left text for a few seconds. |
| Panel | Details, labels and RSS open over the list as one kind of sheet: title, a scrolling body of headed sections, actions bottom-right. Facts are two columns (dim name, value); editable things are fields with their caption above; a list of things has a small remove button per line and an "add" field with its button below. The same sections in the same order on the web and on the desktop. |
| Empty state | One line saying what is missing and one saying how to fix it. |
| Status bar | Total rates, counts, DHT, port; the same facts in the same order on every front end. |

## Avoid

The marks of an interface nobody designed. Most of this list is what
[Impeccable](https://impeccable.style/) checks for; it applies to the native
apps as much as to the web.

- Cards inside cards, and borders around things that are already grouped by
  space.
- Several filled buttons in one view. One primary action; the rest are plain.
- Dim text on a coloured background, or any text under 4.5:1 contrast.
  White text on the accent is the usual offender.
- A coloured stripe down one side of a box to say what kind it is.
- Emoji or Unicode symbols used as icons.
- Scrollbars, placeholders and selection left in the browser's default
  colours.
- A placeholder as the only label of a field.
- Status dots that pulse, badges on everything, icons that only decorate.
- Hover effects that move things (lifts, scales). Hover changes colour only.
- Gradients, glows and shadows as decoration.
- Vague words: "Get started", "Something went wrong", "Are you sure?".
- Equal weight for everything: a screen has one thing that is looked at
  first (here, the torrent table).
- Targets smaller than 28 px, cramped padding, text that is cut off without
  a way to read it in full.

## Words

- Sentence case everywhere: "Add torrents", "Check files again".
- Buttons are verbs. The same action has the same name in every front end
  and in the API docs.
- States, in these words: Fetching metadata, Checking, Downloading, Stalled,
  Seeding, Completed, Queued, Paused, Moving, Error.
- No exclamation marks, no "please", no "successfully". An error says what
  went wrong and, if there is one, what to do about it.

## Keyboard and access

- Everything reachable with the keyboard; focus is always visible (accent
  outline).
- Delete removes, Escape clears the selection or closes, Ctrl/Cmd+A selects
  all, Enter opens details, the arrow keys and Home/End move through the
  list. Shortcuts are the same on every front end, with Cmd for Ctrl on
  macOS.
- Text contrast at least 4.5:1 against its background in both themes.
- Follow the system light/dark setting unless the user picked one.
- Interactive targets at least 28 px; 40 px on touch layouts.

## Platform fit

The content (table, dialogs, settings) is drawn the same everywhere. The
shell follows the platform: window chrome, menus, tray or menu-bar icon,
file dialogs, notifications and keyboard modifiers are the native ones. See
[SHELLS.md](SHELLS.md).

## Adding to the interface

1. Does an existing component do it? Use that.
2. Build it from the tokens. If it needs a new token or component, add it
   to this file in the same change, for every front end.
3. Check it in both themes, at a narrow width, with the keyboard only, and
   with reduce-motion on.
4. Take the screenshot again if it is one of those in the README.
