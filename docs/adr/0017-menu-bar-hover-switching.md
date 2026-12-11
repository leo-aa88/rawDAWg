# ADR 0017 — The menu bar switches menus as the pointer moves along it

Status: accepted · Date: 2026-12-11 · Revised 2026-12-11 after review 6295270605 of PR #78 (the
open menu settled before any menu is drawn; only a pointer click confirms a menu the pointer
opened, and Escape still closes it; an open menu's items do nothing while a file window holds
the main window), and after review 6302408106 (a menu takes one choice a frame, applied once it
is drawn) · Branch `fix/menu-bar-hover` · Requirements: none by ID (UI_UX.md top bar;
ADR 0013 invariant 6 for the held main window)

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

**The menu bar keeps its plain row and gets its own small menu logic in
`crates/app/src/ui/mod.rs`, built on egui's `Popup::menu` with the configuration egui's
`MenuButton` uses. Each frame, `App::menu` draws the four titles first; `menu_bar` then settles,
from that frame's input on all of them and before any menu is drawn, which one menu is open; only
that menu's contents are drawn** (`file_menu`, `edit_menu`, `view_menu`, `help_menu`). So a menu
the pointer leaves draws nothing in the frame of the switch, whichever way along the bar.

The rules, per title:

1. **Activation** (a click, Enter/Space on the focused title, an accessibility tool's click):
   opens or closes its menu, as before.
2. **Pointer moving onto it** while another menu *of the bar* is open: opens this menu in its
   place. Another popup being open (a combo list, a context menu) switches nothing.
3. **A pointer click on a title the pointer opened on its way** (the pointer has stayed on it
   since; `clicked_by(Primary)`): keeps the menu open; a second click closes it. So "click File,
   click Edit" shows Edit, as in v0.4.4, and a tap on another title opens it. Only egui's
   close-on-click is set aside for that one click (`PopupCloseBehavior::IgnoreClicks`): Escape
   in the same frame, or an item's own close, still closes the menu. Enter/Space or an
   accessibility tool's click on that title is an activation (rule 1) and closes it.
4. **A resting pointer** takes nothing over: switching needs pointer movement in that frame
   (`pointer.delta() != 0`).
5. **While a file window holds the main window** (`file_window_blocks_main_window`, read as the
   bar is drawn, so also in the frame whose logic opened that window): no menu opens or switches,
   by click or by hover, and a menu already open is drawn disabled, its items doing nothing
   (a pointer release on one in that first frame, before the wait box covers the menu, used to
   act); Escape still closes it.

**A menu takes one choice a frame.** Its items only report which was clicked first, in the
menu's order (`MenuChoice`); `App::menu` closes the menu and applies that one choice
(`apply_menu_choice`) once the menu is drawn. An accessibility tool can click several items in
one frame, and the first may open a window that holds the main window: File › Open… and Save As…
clicked together used to open Open and replace it by Save As before either window was drawn.

The bar's memory (the menu the pointer opened, while it stays on its title) lives in egui's
temporary data, as egui's own menu bar keeps it.

## Alternatives

- **egui's `MenuBar` as is**: the three defects above.
- **egui's `MenuBar`, corrected after the fact** (reopen the toggled menu, undo a switch that
  followed no movement): the switch happens inside `MenuButton::ui`, so undoing it costs a
  frame with the wrong menu drawn, and the held frame still needs a guard of its own.
- **One menu per title deciding as it is drawn** (this ADR's first revision): the menu a switch
  leaves is drawn first when it lies left of the new one, so both are on screen in that frame;
  reopening a confirmed menu after egui closed it also overrode Escape in that frame.
- **Disable the whole bar while held** (`add_enabled_ui`): also stops the titles, but greys them
  while Save As is up, a visible change for no gain over issuing no open command.
- **Close every main-window popup when a file window opens**: changes the designed behaviour
  that Escape closes a menu left open before it closes Save As
  (`the_editors_take_no_keys_while_a_file_window_holds_the_main_window`).

## Compatibility

UI behaviour only: no file, preference or plugin change. The bar's layout and look are those of
v0.4.4 (the same row and buttons); the menus' contents, style and close behaviour are egui's menu
defaults, as before.

## Scope

Changes: how the four titles of the main window's menu bar open and close their menus, that an
open menu's items do nothing while a file window holds the main window, and that a menu takes one
choice a frame. Leaves untouched: what each of the menus' items does, other popups and context menus, the toolbar, the Save As / Open
windows and their wait box, keyboard shortcuts.

## Invariants

1. At most one menu of the bar is open, and only the open one is drawn.
2. While a menu of the bar is open, the pointer moving onto another title opens that title's menu
   in that frame, and the menu it leaves draws nothing in that frame (the new one shows from the
   next frame: egui's sizing pass for a popup just opened).
3. With no menu of the bar open, or with another popup open, hovering opens none.
4. A title's activation opens its menu if closed and closes it if open, except a pointer click on
   a title the pointer opened on its way, which keeps it open; Escape closes the open menu in any
   frame.
5. A pointer that does not move switches no menu.
6. While a file window holds the main window, including that window's first frame, no menu of the
   bar opens or switches and an open menu's items do nothing; Escape still closes it.
7. An open menu takes at most one choice a frame, the first clicked in its order, applied once the
   menu is drawn; the menu closes on it.

## Failure model

- A press that begins on a title and drags: egui keeps the hover on the pressed widget, so no
  other title switches.
- The menu opened by the pointer closed meanwhile (Escape, a click elsewhere, an item): its mark
  is dropped unless that menu is open and the pointer is on its title.
- Another popup open: it is not the bar's, so nothing switches; activating a title replaces it
  (egui's one popup per window), as before.
- Escape, or an item's close, in the frame of a confirming click: the menu closes (only the
  click's own close is set aside).
- Several items activated in one frame (an accessibility tool's queued clicks): only the first,
  in the menu's order, acts.

## Accepted limitations

- The pointer's first position in the window counts as no movement (egui reports zero delta
  for it): entering the window straight onto a title switches on the next movement.
- The click that closes a menu by landing outside it also acts on what is under it (egui's popup
  behaviour, unchanged from v0.4.4).
- No Left/Right arrow keys between the bar's menus (egui has none; unchanged).
- A menu already open when a file window opens stays open under the wait box, disabled; Escape
  closes it first, then the window (designed before this change).
- A click inside a menu, also on an item that is disabled while held, closes the menu (egui's
  close-on-click, unchanged).

## Verification

UI tests in `crates/app/src/ui/tests.rs`, driving the real `App` through egui input events:
`once_a_menu_is_open_hovering_another_in_the_menu_bar_opens_that_one` (invariants 1–3, other
popups), `on_the_frame_the_pointer_switches_menus_the_old_menu_is_gone` (2, both directions, read
from that frame's own accessibility tree), `clicking_another_title_while_a_menu_is_open_opens_that_one`
(4, mouse and tap), `only_a_pointer_click_keeps_a_menu_the_pointer_opened` (4, an accessibility
click closes; Escape wins over the confirming click),
`a_menu_opened_without_the_mouse_stays_open_under_a_resting_pointer` (5, accessibility click and
keyboard), `no_menu_of_the_bar_opens_in_the_frame_a_file_window_takes_the_main_window` (6, by
hover and by click; File › Export… and Edit › Undo out of reach),
`an_open_menus_items_do_nothing_once_a_file_window_takes_the_main_window` (6, a release on Undo
in the frame of Ctrl+S; Escape closes a menu left open),
`a_menu_takes_one_choice_a_frame_the_first_in_its_order` (7, File › Open… with Save As…, Edit ›
Undo with Redo, by accessibility clicks in one frame). Each rule was broken on purpose (fourteen
mutations of `App::menu`, the menus and `menu_bar`) and each break failed a test. Not checked: a real GUI
pass on Windows and Ubuntu (GUI-01).
