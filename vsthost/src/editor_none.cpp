// No editor windows outside Windows (the Linux build is a test harness).
#include "editor.h"

namespace cf {

bool editorSupported(Plugin&) {
    return false;
}

void showEditor(Plugin&, bool) {}

void closeEditor(Plugin&) {}

} // namespace cf
