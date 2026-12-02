/* One-shot Ubuntu test broker. Both endpoints are loopback-only in the SSH
 * server container. Use FreeRDP's server API to issue a standard redirection. */
#include <arpa/inet.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>
#include <freerdp/freerdp.h>
#include <freerdp/peer.h>
#include <freerdp/crypto/certificate.h>
#include <freerdp/crypto/privatekey.h>
#include <freerdp/channels/channels.h>
#include <freerdp/channels/wtsvc.h>
#include <winpr/ssl.h>
#include <winpr/synch.h>

static BOOL sent = FALSE;
static BOOL dns_target = FALSE;

static BOOL connected(freerdp_peer* peer) { (void)peer; return TRUE; }

static BOOL redirect_client(freerdp_peer* peer) {
    if (sent) return TRUE;
    rdpRedirection* r = redirection_new();
    if (!r) return FALSE;
    const UINT32 kind = dns_target ? LB_TARGET_FQDN : LB_TARGET_NET_ADDRESS;
    const char* host = dns_target ? "backend.zterm.test" : "127.0.0.3";
    sent = redirection_set_session_id(r, 1) &&
           redirection_set_flags(r, kind) &&
           redirection_set_string_option(r, kind, host) &&
           redirection_settings_are_valid(r, NULL) &&
           peer->SendServerRedirection(peer, r);
    redirection_free(r);
    if (sent) fprintf(stderr, "RDP redirected to %s\n", host);
    return sent;
}

int main(int argc, char** argv) {
    dns_target = argc == 5 && strcmp(argv[4], "--dns") == 0;
    if (argc != 4 && !dns_target) { fprintf(stderr, "usage: broker cert.pem key.pem test.sam [--dns]\n"); return 2; }
    if (!WTSRegisterWtsApiFunctionTable(FreeRDP_InitWtsApi()) ||
        !winpr_InitializeSSL(WINPR_SSL_INIT_DEFAULT)) return 1;
    const struct sockaddr_in addr = { .sin_family = AF_INET, .sin_port = htons(3390),
                                      .sin_addr.s_addr = htonl(INADDR_LOOPBACK) };
    int listener = socket(AF_INET, SOCK_STREAM, 0);
    int one = 1;
    if (listener < 0 || setsockopt(listener,SOL_SOCKET,SO_REUSEADDR,&one,sizeof(one)) < 0 ||
        bind(listener,(const struct sockaddr*)&addr,sizeof(addr)) < 0 || listen(listener,1) < 0) {
        perror("broker listen"); return 1;
    }
    fprintf(stderr,"RDP broker ready on 127.0.0.1:3390\n");
    int fd = accept(listener,NULL,NULL);
    close(listener); /* A second connection to the broker is a test failure. */
    if (fd < 0) return 1;
    freerdp_peer* peer = freerdp_peer_new(fd);
    if (!peer || !freerdp_peer_context_new(peer)) return 1;
    rdpSettings* settings = peer->context->settings;
    rdpCertificate* cert = freerdp_certificate_new_from_file(argv[1]);
    rdpPrivateKey* key = freerdp_key_new_from_file(argv[2]);
    if (!cert || !key ||
        !freerdp_settings_set_pointer_len(settings, FreeRDP_RdpServerCertificate, cert, 1) ||
        !freerdp_settings_set_pointer_len(settings, FreeRDP_RdpServerRsaKey, key, 1) ||
        !freerdp_settings_set_bool(settings, FreeRDP_RdpSecurity, FALSE) ||
        !freerdp_settings_set_bool(settings, FreeRDP_NlaSecurity, TRUE) ||
        !freerdp_settings_set_bool(settings, FreeRDP_TlsSecurity, FALSE) ||
        !freerdp_settings_set_string(settings, FreeRDP_NtlmSamFile, argv[3])) return 1;
    peer->PostConnect = connected;
    peer->Activate = redirect_client;
    if (!peer->Initialize(peer)) return 1;
    for (;;) {
        HANDLE events[MAXIMUM_WAIT_OBJECTS];
        DWORD n = peer->GetEventHandles(peer,events,MAXIMUM_WAIT_OBJECTS);
        if (!n || WaitForMultipleObjects(n,events,FALSE,12000) >= n ||
            !peer->CheckFileDescriptor(peer)) break;
    }
    peer->Disconnect(peer);
    freerdp_peer_context_free(peer);
    freerdp_peer_free(peer);
    return sent ? 0 : 1;
}
