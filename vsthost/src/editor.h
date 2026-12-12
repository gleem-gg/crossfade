// Plugins' own editor windows. Implemented for Windows (editor_win.cpp);
// elsewhere (the Linux test build) no plugin offers one.
#pragma once

namespace cf {

class Plugin;

/// Whether the plugin has an editor this platform can show.
bool editorSupported(Plugin& plugin);
/// Open (and raise) or close the plugin's editor window.
void showEditor(Plugin& plugin, bool on);
/// Close the editor window without reporting it (shutdown).
void closeEditor(Plugin& plugin);

} // namespace cf
