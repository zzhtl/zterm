#pragma once
#include <freerdp/client.h>
#include <freerdp/transport_io.h>
#include <freerdp/client/cliprdr.h>
#include <freerdp/client/disp.h>
#include <stdint.h>

typedef struct {
    rdpClientContext client; /* FreeRDP requires the base context at offset zero. */
    void* rust;
    CliprdrClientContext* clip;
    DispClientContext* display;
    CRITICAL_SECTION channels;
    BOOL file_streams;
    BOOL display_ready;
    pTCPConnect native_tcp;
    pConnectCallback native_redirect;
} ZContext;

typedef struct {
    const char *host, *user, *password, *domain, *share;
    uint16_t port, width, height;
    int tunnel, prepared;
} ZConfig;

enum { Z_READY, Z_OFFER, Z_GET_DATA, Z_DATA, Z_GET_FILE, Z_FILE, Z_REJECT };
enum { Z_ANNOUNCE, Z_REQUEST, Z_RESPOND, Z_READ_FILE, Z_SEND_FILE };
enum { Z_EMPTY, Z_TEXT, Z_IMAGE, Z_FILES };
#define Z_FILE_FORMAT 0xC001

/* Rust callbacks borrow all C buffers only for the duration of the call. */
void z_frame(void* rust, const uint8_t* pixels, uint32_t width, uint32_t height,
             uint32_t stride, int x, int y, int w, int h);
int z_verify(void* rust, const char* host, uint16_t port, const char* fingerprint, const char* subject);
int z_tunnel_socket(void* rust, const char* host, int port);
int z_take_socket(void* rust, const char* host, int port);
void z_clip_event(void* rust, uint32_t op, uint32_t id, uint32_t index,
                  uint32_t flags, uint64_t offset, uint32_t count,
                  const uint8_t* data, uint32_t len);
void z_bind_clip(ZContext* c, CliprdrClientContext* clip);
