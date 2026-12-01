#include "bridge.h"
#include <winpr/clipboard.h>
#include <string.h>

static UINT caps(CliprdrClientContext* clip, const CLIPRDR_CAPABILITIES* msg) {
    ZContext* c = clip->custom;
    const BYTE* bytes = (const BYTE*)msg->capabilitySets;
    for (UINT32 i = 0; i < msg->cCapabilitiesSets; i++) {
        const CLIPRDR_CAPABILITY_SET* set = (const CLIPRDR_CAPABILITY_SET*)bytes;
        if (set->capabilitySetType == CB_CAPSTYPE_GENERAL &&
            set->capabilitySetLength >= CB_CAPSTYPE_GENERAL_LEN) {
            const CLIPRDR_GENERAL_CAPABILITY_SET* general = (const void*)set;
            EnterCriticalSection(&c->channels);
            c->file_streams = (general->generalFlags & CB_STREAM_FILECLIP_ENABLED) != 0;
            LeaveCriticalSection(&c->channels);
        }
        bytes += set->capabilitySetLength;
    }
    return CHANNEL_RC_OK;
}

static UINT ready(CliprdrClientContext* clip, const CLIPRDR_MONITOR_READY* msg) {
    (void)msg;
    CLIPRDR_GENERAL_CAPABILITY_SET general = {CB_CAPSTYPE_GENERAL, CB_CAPSTYPE_GENERAL_LEN,
        CB_CAPS_VERSION_2, CB_USE_LONG_FORMAT_NAMES | CB_STREAM_FILECLIP_ENABLED | CB_FILECLIP_NO_FILE_PATHS};
    CLIPRDR_CAPABILITIES response = {0};
    response.cCapabilitiesSets = 1;
    response.capabilitySets = (CLIPRDR_CAPABILITY_SET*)&general;
    UINT rc = clip->ClientCapabilities(clip, &response);
    if (rc == CHANNEL_RC_OK)
        z_clip_event(((ZContext*)clip->custom)->rust, Z_READY, 0, 0, 0, 0, 0, NULL, 0);
    return rc;
}

static UINT offer(CliprdrClientContext* clip, const CLIPRDR_FORMAT_LIST* msg) {
    uint32_t kind = Z_EMPTY, id = 0;
    for (UINT32 i = 0; i < msg->numFormats; ++i) {
        const CLIPRDR_FORMAT* f = &msg->formats[i];
        uint32_t candidate = Z_EMPTY;
        if (f->formatName && !strcmp(f->formatName, "FileGroupDescriptorW")) candidate = Z_FILES;
        else if (f->formatId == CF_DIB || f->formatId == CF_DIBV5) candidate = Z_IMAGE;
        else if (f->formatId == CF_UNICODETEXT) candidate = Z_TEXT;
        if (candidate > kind) { kind = candidate; id = f->formatId; }
    }
    CLIPRDR_FORMAT_LIST_RESPONSE ack = {0};
    ack.common.msgFlags = CB_RESPONSE_OK;
    UINT rc = clip->ClientFormatListResponse(clip, &ack);
    if (rc == CHANNEL_RC_OK)
        z_clip_event(((ZContext*)clip->custom)->rust, Z_OFFER, id, 0, kind, 0, 0, NULL, 0);
    return rc;
}
static UINT list_response(CliprdrClientContext* clip, const CLIPRDR_FORMAT_LIST_RESPONSE* msg) {
    if (msg->common.msgFlags & CB_RESPONSE_FAIL)
        z_clip_event(((ZContext*)clip->custom)->rust, Z_REJECT, 0, 0, 0, 0, 0, NULL, 0);
    return CHANNEL_RC_OK;
}
static UINT get_data(CliprdrClientContext* clip, const CLIPRDR_FORMAT_DATA_REQUEST* msg) {
    z_clip_event(((ZContext*)clip->custom)->rust, Z_GET_DATA, msg->requestedFormatId, 0, 0, 0, 0, NULL, 0);
    return CHANNEL_RC_OK;
}
static UINT data(CliprdrClientContext* clip, const CLIPRDR_FORMAT_DATA_RESPONSE* msg) {
    z_clip_event(((ZContext*)clip->custom)->rust, Z_DATA, 0, 0, msg->common.msgFlags, 0, 0,
                 msg->requestedFormatData, msg->common.dataLen);
    return CHANNEL_RC_OK;
}
static UINT get_file(CliprdrClientContext* clip, const CLIPRDR_FILE_CONTENTS_REQUEST* msg) {
    uint64_t offset = ((uint64_t)msg->nPositionHigh << 32) | msg->nPositionLow;
    z_clip_event(((ZContext*)clip->custom)->rust, Z_GET_FILE, msg->streamId, msg->listIndex,
                 msg->dwFlags, offset, msg->cbRequested, NULL, 0);
    return CHANNEL_RC_OK;
}
static UINT file(CliprdrClientContext* clip, const CLIPRDR_FILE_CONTENTS_RESPONSE* msg) {
    z_clip_event(((ZContext*)clip->custom)->rust, Z_FILE, msg->streamId, 0, msg->common.msgFlags,
                 0, 0, msg->requestedData, msg->cbRequested);
    return CHANNEL_RC_OK;
}

void z_bind_clip(ZContext* c, CliprdrClientContext* clip) {
    clip->custom = c;
    clip->MonitorReady = ready;
    clip->ServerCapabilities = caps;
    clip->ServerFormatList = offer;
    clip->ServerFormatListResponse = list_response;
    clip->ServerFormatDataRequest = get_data;
    clip->ServerFormatDataResponse = data;
    clip->ServerFileContentsRequest = get_file;
    clip->ServerFileContentsResponse = file;
}

/* Called on the RDP thread. FreeRDP copies outgoing buffers before returning. */
int z_clip_send(ZContext* c, uint32_t op, uint32_t id, uint32_t index, uint32_t flags,
                uint64_t offset, uint32_t count, const uint8_t* bytes, uint32_t len) {
    UINT rc = ERROR_NOT_SUPPORTED;
    EnterCriticalSection(&c->channels);
    CliprdrClientContext* clip = c->clip;
    if (!clip) goto done;
    switch (op) {
    case Z_ANNOUNCE: {
        CLIPRDR_FORMAT format = {0};
        CLIPRDR_FORMAT_LIST list = {0};
        if (id == Z_TEXT) format.formatId = CF_UNICODETEXT;
        if (id == Z_IMAGE) format.formatId = CF_DIB;
        if (id == Z_FILES && c->file_streams) {
            format.formatId = Z_FILE_FORMAT;
            format.formatName = "FileGroupDescriptorW";
        }
        list.numFormats = format.formatId ? 1 : 0;
        list.formats = &format;
        rc = clip->ClientFormatList(clip, &list);
        if (id == Z_FILES && !c->file_streams) rc = ERROR_NOT_SUPPORTED;
        break;
    }
    case Z_REQUEST: {
        CLIPRDR_FORMAT_DATA_REQUEST request = {0};
        request.requestedFormatId = id;
        rc = clip->ClientFormatDataRequest(clip, &request);
        break;
    }
    case Z_RESPOND: {
        CLIPRDR_FORMAT_DATA_RESPONSE response = {0};
        response.common.msgFlags = (UINT16)flags;
        response.common.dataLen = len;
        response.requestedFormatData = bytes;
        rc = clip->ClientFormatDataResponse(clip, &response);
        break;
    }
    case Z_READ_FILE: {
        CLIPRDR_FILE_CONTENTS_REQUEST request = {0};
        request.streamId = id; request.listIndex = index; request.dwFlags = flags;
        request.nPositionLow = (UINT32)offset; request.nPositionHigh = (UINT32)(offset >> 32);
        request.cbRequested = count;
        rc = clip->ClientFileContentsRequest(clip, &request);
        break;
    }
    case Z_SEND_FILE: {
        CLIPRDR_FILE_CONTENTS_RESPONSE response = {0};
        response.common.msgFlags = (UINT16)flags;
        response.streamId = id; response.cbRequested = len; response.requestedData = bytes;
        rc = clip->ClientFileContentsResponse(clip, &response);
        break;
    }
    }
done:
    LeaveCriticalSection(&c->channels);
    return rc == CHANNEL_RC_OK;
}
