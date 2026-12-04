//go:build !ci

#include <stddef.h>
#include <stdint.h>

// The pinned webview_go Go API wraps a failed constructor in a non-nil
// interface and does not expose the browser controller. Use its public C ABI
// so neither a missing window nor a failed renderer can reach webview_bind.
typedef void *webview_t;
typedef enum { UI_WINDOW, UI_WIDGET, BROWSER_CONTROLLER } handle_kind;
typedef enum { WEBVIEW_HINT_NONE, WEBVIEW_HINT_MIN, WEBVIEW_HINT_MAX, WEBVIEW_HINT_FIXED } size_hint;
extern webview_t webview_create(int debug, void *parent);
extern void *webview_get_native_handle(webview_t view, handle_kind kind);
extern void webview_destroy(webview_t view);
extern void webview_set_title(webview_t view, const char *title);
extern void webview_set_size(webview_t view, int width, int height, size_hint hint);
extern void webview_bind(webview_t view, const char *name,
                         void (*fn)(const char *, const char *, void *), void *context);
extern void webview_return(webview_t view, const char *id, int status, const char *result);
extern void webview_init(webview_t view, const char *script);
extern void webview_navigate(webview_t view, const char *url);
extern void webview_run(webview_t view);
extern void webview_terminate(webview_t view);
extern int scReceiveSession(uintptr_t session, const char *message);

struct login_context {
    webview_t view;
    uintptr_t session;
};

static void receive(const char *id, const char *message, void *context) {
    struct login_context *login = context;
    if (scReceiveSession(login->session, message)) {
        webview_terminate(login->view);
    } else {
        webview_return(login->view, id, 0, "null");
    }
}

int scLoginWindow(const char *script, const char *url, uintptr_t session) {
    webview_t view = webview_create(0, NULL);
    if (!view) return 0;
    if (!webview_get_native_handle(view, BROWSER_CONTROLLER)) {
        webview_destroy(view);
        return 0;
    }
    struct login_context login = {view, session};
    webview_set_title(view, "Вход в SoundCloud — SC Player");
    webview_set_size(view, 480, 720, WEBVIEW_HINT_NONE);
    webview_bind(view, "scPlayerToken", receive, &login);
    webview_init(view, script);
    webview_navigate(view, url);
    webview_run(view);
    webview_destroy(view);
    return 1;
}
