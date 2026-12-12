// Plugins' own editors on Windows: each IPlugView is attached to a
// top-level window of ours, sized to the view (and resizable when the view
// is). Runs on the main thread, which pumps the window messages.
#include "editor.h"

#define WIN32_LEAN_AND_MEAN
#include <windows.h>

#include "pluginterfaces/base/funknownimpl.h"
#include "pluginterfaces/gui/iplugview.h"
#include "pluginterfaces/gui/iplugviewcontentscalesupport.h"
#include "rack.h"
#include "textconv.h"

namespace cf {

using namespace Steinberg;

class PlugFrame;

struct Editor {
    Plugin* plugin = nullptr;
    HWND hwnd = nullptr;
    IPtr<IPlugView> view;
    IPtr<PlugFrame> frame;
    bool resizable = false;
    bool attached = false;
    /// Set while we resize the window ourselves: the resulting WM_SIZE
    /// must not be fed back into the view.
    bool resizing = false;
};

class PlugFrame : public U::Implements<U::Directly<IPlugFrame>> {
public:
    explicit PlugFrame(Editor* editor) : editor_(editor) {}
    void detach() { editor_ = nullptr; }
    tresult PLUGIN_API resizeView(IPlugView* view, ViewRect* newSize) override;

private:
    Editor* editor_;
};

namespace {

const wchar_t kClassName[] = L"CrossfadeVstEditor";

DWORD styleFor(bool resizable) {
    DWORD style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
    if (!resizable)
        style &= ~(WS_THICKFRAME | WS_MAXIMIZEBOX);
    return style;
}

/// Resize the window so its client area is `width` x `height`.
void fitWindow(Editor* e, int width, int height) {
    RECT r {0, 0, width, height};
    AdjustWindowRectExForDpi(&r, styleFor(e->resizable), FALSE, 0, GetDpiForWindow(e->hwnd));
    e->resizing = true;
    SetWindowPos(e->hwnd, nullptr, 0, 0, r.right - r.left, r.bottom - r.top,
                 SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE);
    e->resizing = false;
}

void setScale(Editor* e, UINT dpi) {
    if (auto scale = U::cast<IPlugViewContentScaleSupport>(e->view))
        scale->setContentScaleFactor(static_cast<IPlugViewContentScaleSupport::ScaleFactor>(dpi) /
                                     96.0f);
}

/// Close the window as the user did: keep what they edited, tell Crossfade.
void closedByUser(Editor* e) {
    Plugin* plugin = e->plugin;
    closeEditor(*plugin);
    plugin->saveState();
    json::Value msg = json::Value::object();
    msg.set("reply", "ui");
    msg.set("cfg_id", plugin->cfgId());
    msg.set("visible", false);
    reply(msg);
}

LRESULT CALLBACK windowProc(HWND hwnd, UINT msg, WPARAM wParam, LPARAM lParam) {
    if (msg == WM_NCCREATE) {
        auto* create = reinterpret_cast<CREATESTRUCTW*>(lParam);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(create->lpCreateParams));
    }
    auto* e = reinterpret_cast<Editor*>(GetWindowLongPtrW(hwnd, GWLP_USERDATA));
    switch (msg) {
    case WM_SIZE:
        if (e && e->view && !e->resizing && e->resizable && wParam != SIZE_MINIMIZED) {
            ViewRect r {0, 0, LOWORD(lParam), HIWORD(lParam)};
            e->view->checkSizeConstraint(&r);
            e->view->onSize(&r);
        }
        return 0;
    case WM_DPICHANGED:
        if (e && e->view) {
            setScale(e, HIWORD(wParam));
            const RECT* s = reinterpret_cast<const RECT*>(lParam);
            SetWindowPos(hwnd, nullptr, s->left, s->top, s->right - s->left, s->bottom - s->top,
                         SWP_NOZORDER | SWP_NOACTIVATE);
            ViewRect r {};
            if (e->view->getSize(&r) == kResultTrue)
                fitWindow(e, r.getWidth(), r.getHeight());
        }
        return 0;
    case WM_CLOSE:
        if (e)
            closedByUser(e);
        else
            DestroyWindow(hwnd);
        return 0;
    default:
        return DefWindowProcW(hwnd, msg, wParam, lParam);
    }
}

void registerClass() {
    static bool registered = false;
    if (registered)
        return;
    WNDCLASSEXW wc {};
    wc.cbSize = sizeof wc;
    wc.lpfnWndProc = windowProc;
    wc.hInstance = GetModuleHandleW(nullptr);
    wc.hCursor = LoadCursorW(nullptr, IDC_ARROW);
    wc.hbrBackground = static_cast<HBRUSH>(GetStockObject(BLACK_BRUSH));
    wc.hIcon = LoadIconW(GetModuleHandleW(nullptr), MAKEINTRESOURCEW(1));
    wc.lpszClassName = kClassName;
    registered = RegisterClassExW(&wc) != 0;
}

void reportError(Plugin& plugin, const char* text) {
    json::Value msg = json::Value::object();
    msg.set("reply", "error");
    msg.set("cfg_id", plugin.cfgId());
    msg.set("error", text);
    reply(msg);
}

} // namespace

tresult PLUGIN_API PlugFrame::resizeView(IPlugView* view, ViewRect* newSize) {
    if (!editor_ || !editor_->hwnd || !view || !newSize)
        return kInvalidArgument;
    fitWindow(editor_, newSize->getWidth(), newSize->getHeight());
    RECT client {};
    GetClientRect(editor_->hwnd, &client);
    ViewRect r {0, 0, client.right, client.bottom};
    view->onSize(&r);
    return kResultTrue;
}

bool editorSupported(Plugin& plugin) {
    auto* controller = plugin.controller();
    if (!controller)
        return false;
    IPtr<IPlugView> view = owned(controller->createView(Vst::ViewType::kEditor));
    return view && view->isPlatformTypeSupported(kPlatformTypeHWND) == kResultTrue;
}

void showEditor(Plugin& plugin, bool on) {
    if (!on) {
        if (plugin.editor)
            closedByUser(plugin.editor);
        return;
    }
    if (plugin.editor) {
        ShowWindow(plugin.editor->hwnd, SW_SHOWNORMAL);
        SetForegroundWindow(plugin.editor->hwnd);
        return;
    }
    auto* controller = plugin.controller();
    if (!controller)
        return;
    IPtr<IPlugView> view = owned(controller->createView(Vst::ViewType::kEditor));
    if (!view || view->isPlatformTypeSupported(kPlatformTypeHWND) != kResultTrue) {
        reportError(plugin, "The plugin has no editor window");
        return;
    }

    registerClass();
    auto* e = new Editor;
    e->plugin = &plugin;
    e->view = view;
    e->frame = owned(new PlugFrame(e));
    e->resizable = view->canResize() == kResultTrue;
    std::wstring title = widen(plugin.name());
    e->hwnd = CreateWindowExW(0, kClassName, title.c_str(), styleFor(e->resizable), CW_USEDEFAULT,
                              CW_USEDEFAULT, 640, 480, nullptr, nullptr, GetModuleHandleW(nullptr),
                              e);
    if (!e->hwnd) {
        delete e;
        reportError(plugin, "The editor window could not be created");
        return;
    }
    plugin.editor = e;

    setScale(e, GetDpiForWindow(e->hwnd));
    view->setFrame(e->frame);
    ViewRect r {};
    if (view->getSize(&r) == kResultTrue)
        fitWindow(e, r.getWidth(), r.getHeight());
    e->attached = view->attached(e->hwnd, kPlatformTypeHWND) == kResultOk;
    if (!e->attached) {
        closeEditor(plugin);
        reportError(plugin, "The plugin's editor could not be opened");
        return;
    }
    // Some views only know their size once attached.
    if (view->getSize(&r) == kResultTrue)
        fitWindow(e, r.getWidth(), r.getHeight());
    ShowWindow(e->hwnd, SW_SHOWNORMAL);
    SetForegroundWindow(e->hwnd);
}

void closeEditor(Plugin& plugin) {
    Editor* e = plugin.editor;
    if (!e)
        return;
    plugin.editor = nullptr;
    if (e->view) {
        if (e->attached)
            e->view->removed();
        e->view->setFrame(nullptr);
    }
    e->view = nullptr;
    if (e->frame)
        e->frame->detach();
    e->frame = nullptr;
    if (e->hwnd) {
        SetWindowLongPtrW(e->hwnd, GWLP_USERDATA, 0);
        DestroyWindow(e->hwnd);
    }
    delete e;
}

} // namespace cf
