# ADR 0017 — The menu bar switches menus as the pointer moves along it

Status: accepted · Date: 2026-12-11 · Branch `fix/menu-bar-hover` · Requirements: none by ID
(UI_UX.md top bar; ADR 0013 invariant 6 for the held main window)

## Context

The owner reported (v0.4.4, Windows): with **File** open, moving the pointer onto **Edit** left
File open. The main window's four menus were `ui.menu_button`s in a plain `ui.horizontal`, so
each was a menu of its own: a click opened or closed it, and hovering did nothing.

egui 0.37 has a menu bar container, `egui::MenuBar`, whose `MenuButton`s switch to the hovered
title while another menu of the bar is open. The first version of this fix used it, and an
adversarial review found three defects, all reproduced in headless UI tests:

- **Click File, then click Edit, showed nothing.** The pointer reaches Edit before the click, so
  hovering opens Edit; the click then toggles it shut (`Popup::menu` toggles on a click), and
  egui's `CloseOnClick` closes it again (a click whose press began while the popup was open). In
  v0.4.4 the same two clicks showed Edit.
- **A menu opened without the mouse was taken over by a resting pointer.** `MenuButton` switches
  on `hovered()` alone: with the pointer resting on File, Edit opened from the keyboard (Tab,
  Space) or by a screen reader's click became File in the same frame.
- **A menu could open over the Save As wait box.** In the frame whose logic opens Save As or Open
  (Ctrl+S on a project never saved), the wait box's backdrop is not yet in egui's hit test, so a
  title can still be hovered; a menu opened then is raised with the wait box and, once Save As
  had been shown before, stays above it, its items in reach (File › New…, Export…, Edit › Undo
  while the main window is held: against ADR 0013 invariant 6). A click released on a title in
  that frame did the same before this change.

egui's `MenuBar` also tags the row `UiKind::Menu`, which its accessibility tree reports as
`Role::Menu`: the bar became a "menu" of four plain buttons.

## Decision

**The menu bar keeps its plain row and gets its own small menu logic, `bar_menu` in
`crates/app/src/ui/mod.rs`, built on egui's `Popup::menu` with the configuration egui's
`MenuButton` uses.** Each title:

1. **Click** (also Enter/Space on the focused title, or an accessibility tool's click): opens or
   closes its menu, as before.
2. **Pointer moving onto it** while another menu *of the bar* is open: opens this menu in its
   place. Another popup being open (a combo list, a context menu) switches nothing.
3. **Click on a title the pointer opened on its way** (the pointer has stayed on it since): keeps
   the menu open, and reopens it after egui's close-on-click; a second click closes it. So
   "click File, click Edit" shows Edit, as in v0.4.4, and a tap on another title opens it.
4. **A resting pointer** takes nothing over: switching needs pointer movement in that frame
   (`pointer.delta() != 0`).
5. **While a file window holds the main window** (`file_window_blocks_main_window`, read as the
   bar is drawn, so also in the frame whose logic opened that window): no menu opens, by click
   or by hover.

The bar's memory (the menu shown last, the menu opened by hovering) lives in egui's temporary
data, as egui's own menu bar keeps it.

## Alternatives

- **egui's `MenuBar` as is**: the three defects above.
- **egui's `MenuBar`, corrected after the fact** (reopen the toggled menu, undo a switch that
  followed no movement): the switch happens inside `MenuButton::ui`, so undoing it costs a
  frame with the wrong menu drawn, and the held frame still needs a guard of its own.
- **Disable the whole bar while held** (`add_enabled_ui`): also stops both paths, but greys the
  titles while Save As is up, a visible change for no gain over issuing no open command.
- **Close every main-window popup when a file window opens**: changes the designed behaviour
  that Escape closes a menu left open before it closes Save As
  (`the_editors_take_no_keys_while_a_file_window_holds_the_main_window`).

## Compatibility

UI behaviour only: no file, preference or plugin change. The bar's layout and look are those of
v0.4.4 (the same row and buttons); the menus' contents, style and close behaviour are egui's menu
defaults, as before.

## Scope

Changes: how the four titles of the main window's menu bar open and close their menus. Leaves
untouched: the menus' items and what they do, other popups and context menus, the toolbar, the
Save As / Open windows and their wait box, keyboard shortcuts.

## Invariants

1. At most one menu of the bar is open (egui keeps one popup per window).
2. While a menu of the bar is open, the pointer moving onto another title opens that title's
   menu within the same frame.
3. With no menu of the bar open, hovering opens none.
4. A click on a title whose menu is closed opens it; a click on the title of a menu that was open
   before the pointer arrived on that title closes it; a click on a title the pointer opened on
   its way keeps it open.
5. A pointer that does not move switches no menu.
6. No menu of the bar opens while a file window holds the main window, including that window's
   first frame.

## Failure model

- A press that begins on a title and drags: egui keeps the hover on the pressed widget, so no
  other title switches.
- A stale "shown" memory (that menu closed by Escape, a click elsewhere, or an item): switching
  checks that it is still open.
- Another popup open: it is not the bar's, so nothing switches; clicking a title replaces it
  (egui's one popup per window), as before.

## Accepted limitations

- The pointer's first position in the window counts as no movement (egui reports zero delta
  for it): entering the window straight onto a title switches on the next movement.
- The click that closes a menu by landing outside it also acts on what is under it (egui's popup
  behaviour, unchanged from v0.4.4).
- No Left/Right arrow keys between the bar's menus (egui has none; unchanged).
- A menu already open when a file window opens stays open under the wait box; Escape closes it
  first, then the window (designed before this change).

## Verification

UI tests in `crates/app/src/ui/tests.rs`, driving the real `App` through egui input events:
`once_a_menu_is_open_hovering_another_in_the_menu_bar_opens_that_one` (invariants 1–3, other
popups), `clicking_another_title_while_a_menu_is_open_opens_that_one` (4, mouse and tap),
`a_menu_opened_without_the_mouse_stays_open_under_a_resting_pointer` (5, accessibility click and
keyboard), `no_menu_of_the_bar_opens_in_the_frame_a_file_window_takes_the_main_window` (6, by
hover and by click; File › Export… and Edit › Undo out of reach). Each rule was broken on purpose
(seven mutations of `bar_menu`) and each break failed a test. Not checked: a real GUI pass on
Windows and Ubuntu (GUI-01).
