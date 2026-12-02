#include "bridge.h"
#include <freerdp/config.h>
#include <freerdp/client/cmdline.h>
#include <freerdp/error.h>
#include <freerdp/redirection.h>
#include <freerdp/gdi/gdi.h>
#include <freerdp/transport_io.h>
#include <winpr/synch.h>
#include <string.h>

static BOOL begin_paint(rdpContext* base) {
    HGDI_WND window = base->gdi->primary->hdc->hwnd;
    window->invalid->null = TRUE;
    window->ninvalid = 0;
    return TRUE;
}

static BOOL end_paint(rdpContext* base) {
    rdpGdi* gdi = base->gdi;
    HGDI_RGN area = gdi->primary->hdc->hwnd->invalid;
    if (!area->null)
        z_frame(((ZContext*)base)->rust, gdi->primary_buffer, gdi->width, gdi->height,
                gdi->stride, area->x, area->y, area->w, area->h);
    return TRUE;
}

static BOOL resize_desktop(rdpContext* base) {
    return gdi_resize(base->gdi, freerdp_settings_get_uint32(base->settings, FreeRDP_DesktopWidth),
                      freerdp_settings_get_uint32(base->settings, FreeRDP_DesktopHeight));
}

static UINT display_caps(DispClientContext* display, UINT32 n, UINT32 a, UINT32 b) {
    (void)n; (void)a; (void)b;
    ZContext* c = display->custom;
    EnterCriticalSection(&c->channels);
    c->display_ready = TRUE;
    LeaveCriticalSection(&c->channels);
    return CHANNEL_RC_OK;
}

static void connected_channel(void* base, const ChannelConnectedEventArgs* e) {
    ZContext* c = base;
    EnterCriticalSection(&c->channels);
    if (!strcmp(e->name, CLIPRDR_SVC_CHANNEL_NAME)) {
        c->clip = e->pInterface;
        z_bind_clip(c, c->clip);
    } else if (!strcmp(e->name, DISP_DVC_CHANNEL_NAME)) {
        c->display = e->pInterface;
        c->display->custom = c;
        c->display->DisplayControlCaps = display_caps;
    } else
        freerdp_client_OnChannelConnectedEventHandler(base, e);
    LeaveCriticalSection(&c->channels);
}

static void disconnected_channel(void* base, const ChannelDisconnectedEventArgs* e) {
    ZContext* c = base;
    EnterCriticalSection(&c->channels);
    if (!strcmp(e->name, CLIPRDR_SVC_CHANNEL_NAME)) {
        c->clip = NULL;
        c->file_streams = FALSE;
    } else if (!strcmp(e->name, DISP_DVC_CHANNEL_NAME)) {
        c->display = NULL;
        c->display_ready = FALSE;
    } else
        freerdp_client_OnChannelDisconnectedEventHandler(base, e);
    LeaveCriticalSection(&c->channels);
}

static BOOL pre_connect(freerdp* instance) {
    wPubSub* bus = instance->context->pubSub;
    return PubSub_SubscribeChannelConnected(bus, connected_channel) >= 0 &&
           PubSub_SubscribeChannelDisconnected(bus, disconnected_channel) >= 0;
}

static BOOL post_connect(freerdp* instance) {
    if (!gdi_init(instance, PIXEL_FORMAT_RGBA32)) return FALSE;
    rdpUpdate* update = instance->context->update;
    update->BeginPaint = begin_paint;
    update->EndPaint = end_paint;
    update->DesktopResize = resize_desktop;
    return TRUE;
}

static void post_disconnect(freerdp* instance) {
    wPubSub* bus = instance->context->pubSub;
    PubSub_UnsubscribeChannelConnected(bus, connected_channel);
    PubSub_UnsubscribeChannelDisconnected(bus, disconnected_channel);
    gdi_free(instance);
}

static DWORD verify_certificate(freerdp* instance, const char* host, UINT16 port, const char* cn,
                                const char* subject, const char* issuer, const char* fingerprint,
                                DWORD flags) {
    (void)cn; (void)issuer; (void)flags;
    return z_verify(((ZContext*)instance->context)->rust, host, port, fingerprint, subject) ? 1 : 0;
}

static DWORD changed_certificate(freerdp* i, const char* host, UINT16 port, const char* cn,
    const char* subject, const char* issuer, const char* fp, const char* old_subject,
    const char* old_issuer, const char* old_fp, DWORD flags) {
    (void)i; (void)host; (void)port; (void)cn; (void)subject; (void)issuer;
    (void)fp; (void)old_subject; (void)old_issuer; (void)old_fp; (void)flags;
    return 0;
}

static int tunnel_connect(rdpContext* base, rdpSettings* s, const char* host, int port, DWORD ms) {
    (void)s; (void)ms;
    return z_tunnel_socket(((ZContext*)base)->rust, host, port);
}

/* FreeRDP normally checks redirected hostnames in the client's DNS. For
 * SSH direct-tcpip the jump host resolves names. If only names were offered
 * and none was selected, retain the broker's name for TCP, NLA and TLS. */
static BOOL tunnel_redirect(freerdp* instance) {
    ZContext* c = (ZContext*)instance->context;
    rdpSettings* settings = instance->context->settings;
    UINT32 flags = freerdp_settings_get_uint32(settings, FreeRDP_RedirectionFlags);
    if (!(flags & (LB_LOAD_BALANCE_INFO | LB_TARGET_NET_ADDRESS))) {
        const char* selected = freerdp_settings_get_string(settings, FreeRDP_ServerHostname);
        const char* fqdn = (flags & LB_TARGET_FQDN) ?
            freerdp_settings_get_string(settings, FreeRDP_RedirectionTargetFQDN) : NULL;
        const char* netbios = (flags & LB_TARGET_NETBIOS_NAME) ?
            freerdp_settings_get_string(settings, FreeRDP_RedirectionTargetNetBiosName) : NULL;
        const char* name = (fqdn && *fqdn) ? fqdn : netbios;
        BOOL already_selected = selected &&
            ((fqdn && !strcmp(selected, fqdn)) || (netbios && !strcmp(selected, netbios)));
        if (!already_selected && name && *name &&
            !freerdp_settings_set_string(settings, FreeRDP_ServerHostname, name))
            return FALSE;
    }
    return c->native_redirect ? c->native_redirect(instance) : TRUE;
}

/* Consume the actual socket opened during route selection. FreeRDP may need a new
 * socket for a subsequent negotiation; then use its original transport callback. */
static int prepared_connect(rdpContext* base, rdpSettings* s, const char* host, int port, DWORD ms) {
    ZContext* c = (ZContext*)base;
    int fd = z_take_socket(c->rust, host, port);
    return (fd >= 0) ? fd : c->native_tcp(base, s, host, port, ms);
}

void z_free(ZContext* c) {
    DeleteCriticalSection(&c->channels);
    freerdp_client_context_free(&c->client.context);
}

ZContext* z_new(void* rust, const ZConfig* opts) {
    RDP_CLIENT_ENTRY_POINTS ep = {0};
    ep.Size = sizeof(ep);
    ep.Version = RDP_CLIENT_INTERFACE_VERSION;
    ep.ContextSize = sizeof(ZContext);
    ZContext* c = (ZContext*)freerdp_client_context_new(&ep);
    if (!c) return NULL;
    c->rust = rust;
    InitializeCriticalSection(&c->channels);
    rdpContext* base = &c->client.context;
    freerdp* i = base->instance;
    /* Interactive libfreerdp CLI prompts have no stdin in the desktop app. */
    i->AuthenticateEx = NULL;
    i->PreConnect = pre_connect;
    i->PostConnect = post_connect;
    i->PostDisconnect = post_disconnect;
    i->VerifyCertificateEx = verify_certificate;
    i->VerifyChangedCertificateEx = changed_certificate;
    rdpSettings* s = base->settings;
    if (!freerdp_settings_set_string(s, FreeRDP_ServerHostname, opts->host) ||
        !freerdp_settings_set_uint32(s, FreeRDP_ServerPort, opts->port) ||
        !freerdp_settings_set_string(s, FreeRDP_Username, opts->user) ||
        !freerdp_settings_set_string(s, FreeRDP_Password, opts->password) ||
        !freerdp_settings_set_string(s, FreeRDP_Domain, opts->domain) ||
        !freerdp_settings_set_uint32(s, FreeRDP_DesktopWidth, opts->width) ||
        !freerdp_settings_set_uint32(s, FreeRDP_DesktopHeight, opts->height) ||
        !freerdp_settings_set_uint32(s, FreeRDP_ColorDepth, 32) ||
        !freerdp_settings_set_uint32(s, FreeRDP_TcpConnectTimeout, 12000) ||
        !freerdp_settings_set_bool(s, FreeRDP_RdpSecurity, FALSE) ||
        !freerdp_settings_set_bool(s, FreeRDP_SupportGraphicsPipeline, TRUE) ||
#ifdef WITH_GFX_H264
        !freerdp_settings_set_bool(s, FreeRDP_GfxH264, TRUE) ||
#endif
        !freerdp_settings_set_bool(s, FreeRDP_RedirectClipboard, TRUE) ||
        !freerdp_settings_set_bool(s, FreeRDP_SupportDisplayControl, TRUE) ||
        !freerdp_settings_set_bool(s, FreeRDP_DynamicResolutionUpdate, TRUE)) goto error;
    if (opts->share && *opts->share) {
        const char* drive[] = {"drive", "zterm", opts->share};
        if (!freerdp_client_add_device_channel(s, 3, drive)) goto error;
    }
    if (opts->tunnel) {
        c->native_redirect = i->Redirect;
        i->Redirect = tunnel_redirect;
    }
    if (opts->tunnel || opts->prepared) {
        rdpTransportIo io = *freerdp_get_io_callbacks(base);
        c->native_tcp = io.TCPConnect;
        io.TCPConnect = opts->tunnel ? tunnel_connect : prepared_connect;
        if (!freerdp_set_io_callbacks(base, &io)) goto error;
    }
    return c;
error:
    z_free(c);
    return NULL;
}

void* z_wake_new(void) { return CreateEvent(NULL, TRUE, FALSE, NULL); }
void z_wake(void* wake) { SetEvent(wake); }
void z_wake_reset(void* wake) { ResetEvent(wake); }
void z_wake_free(void* wake) { CloseHandle(wake); }
int z_connect(ZContext* c) { return freerdp_connect(c->client.context.instance); }
void z_abort(ZContext* c) { (void)freerdp_abort_connect_context(&c->client.context); }
void z_disconnect(ZContext* c) { (void)freerdp_disconnect(c->client.context.instance); }
uint32_t z_error_code(ZContext* c) { return freerdp_get_last_error(&c->client.context); }
uint32_t z_server_error(ZContext* c) { return freerdp_error_info(c->client.context.instance); }

int z_reactivating(ZContext* c) {
    CONNECTION_STATE state = freerdp_get_state(&c->client.context);
    return state >= CONNECTION_STATE_FINALIZATION_CLIENT_SYNC && state < CONNECTION_STATE_ACTIVE;
}

int z_dispatch(ZContext* c, void* wake) {
    rdpContext* base = &c->client.context;
    HANDLE handles[MAXIMUM_WAIT_OBJECTS] = {wake};
    DWORD n = freerdp_get_event_handles(base, handles + 1, MAXIMUM_WAIT_OBJECTS - 1);
    if (!n || WaitForMultipleObjects(n + 1, handles, FALSE, INFINITE) == WAIT_FAILED) return 0;
    return !freerdp_shall_disconnect_context(base) && freerdp_check_event_handles(base);
}

int z_key(ZContext* c, uint16_t code, int down, int repeat) {
    return freerdp_input_send_keyboard_event_ex(c->client.context.input, down, repeat, code);
}
int z_unicode(ZContext* c, uint16_t unit, int down) {
    return freerdp_input_send_unicode_keyboard_event(c->client.context.input,
        down ? 0 : KBD_FLAGS_RELEASE, unit);
}
int z_mouse(ZContext* c, uint16_t flags, uint16_t x, uint16_t y) {
    return freerdp_input_send_mouse_event(c->client.context.input, flags, x, y);
}

int z_resize(ZContext* c, uint16_t width, uint16_t height) {
    DISPLAY_CONTROL_MONITOR_LAYOUT m = {0};
    m.Flags = DISPLAY_CONTROL_MONITOR_PRIMARY;
    m.Width = width; m.Height = height;
    m.PhysicalWidth = width * 254 / 960; m.PhysicalHeight = height * 254 / 960;
    m.DesktopScaleFactor = 100; m.DeviceScaleFactor = 100;
    EnterCriticalSection(&c->channels);
    int ok = c->display_ready && c->display &&
        c->display->SendMonitorLayout(c->display, 1, &m) == CHANNEL_RC_OK;
    LeaveCriticalSection(&c->channels);
    return ok;
}
