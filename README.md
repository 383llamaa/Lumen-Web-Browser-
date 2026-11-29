# Lumen-Web-Browser-
Lumen is a lightweight, memory-focused desktop web browser for Windows, written in Rust. The browser chrome (tabs, address bar, panels) is drawn with egui on winit and wgpu. Web pages are rendered by wry, which uses Microsoft's WebView2.


## Tabs

- **Vertical tabs**: toggle with the ⇥ / ⇤ button, `Ctrl+Shift+E`, or Settings. The sidebar is resizable.
- **Tab groups**: right-click a tab → *Add to group* (or `Ctrl+Shift+G` for a new group). Groups have a name and colour, collapse with a click, and members always stay together. Right-click a group header to rename, recolour, add a tab, hibernate, ungroup or close the whole group. Links opened from a grouped tab join its group.

## Downloads (`Ctrl+J`)

Queue with a simultaneous-download limit, live progress / speed / ETA, pause and resume (HTTP Range), automatic retry with resume, a shared speed limit, safe file naming (no overwrites, sanitised names), search and filters, and persistence: unfinished downloads survive a restart as paused. Pages that need your sign-in to download can be handed back to the browser with *Download in browser*. Private tabs still refuse downloads.
