#define _POSIX_C_SOURCE 200809L
#define GST_USE_UNSTABLE_API
#include <fcntl.h>
#include <gst/rtp/gstrtpbuffer.h>
#include <gst/sdp/gstsdpmessage.h>
#include <gst/webrtc/webrtc.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#include "../media-process.h"

enum {
    MAX_TRACKS = 4,
    MAX_SDP = 32 * 1024,
    SIGNAL_TIMEOUT = 8 * G_TIME_SPAN_SECOND,
};

struct track {
    int fd;
    GstPad *peer_pad;
    guint32 ssrc;
    int payload;
};

struct rtc {
    GstElement *pipeline;
    GstElement *peer;
    GstBus *bus;
    struct track tracks[MAX_TRACKS];
    unsigned track_count;
    bool h264;
};

static bool check_bus(struct rtc *rtc, GstClockTime timeout)
{
    if (!check_pipeline(rtc->bus, timeout, "WebRTC pipeline ended"))
        return false;
    GstWebRTCPeerConnectionState state;
    g_object_get(rtc->peer, "connection-state", &state, NULL);
    if (state == GST_WEBRTC_PEER_CONNECTION_STATE_FAILED ||
        state == GST_WEBRTC_PEER_CONNECTION_STATE_CLOSED)
        return fail("WebRTC peer disconnected");
    return true;
}

static int number(const char *text, unsigned limit)
{
    guint64 value;
    return text && g_ascii_string_to_unsigned(text, 10, 0, limit, &value, NULL) ? (int)value : -1;
}

static bool high_profile(const char *text)
{
    // profile_idc High (100) or a superset whose decoders also decode High: High 10 (110),
    // High 4:2:2 (122) or High 4:4:4 Predictive (244). Any constraint flags and level.
    if (!text || strlen(text) != 6 || strspn(text, "0123456789abcdefABCDEF") != 6)
        return false;
    static const char *const profiles[] = { "64", "6e", "7a", "f4" };
    for (size_t i = 0; i < G_N_ELEMENTS(profiles); ++i)
        if (g_ascii_strncasecmp(text, profiles[i], 2) == 0)
            return true;
    return false;
}

static GstCaps *rtp_caps(const struct rtc *rtc, int payload)
{
    return gst_caps_new_simple("application/x-rtp",
        "media", G_TYPE_STRING, "video",
        "clock-rate", G_TYPE_INT, 90000,
        "encoding-name", G_TYPE_STRING, rtc->h264 ? "H264" : "H265",
        "payload", G_TYPE_INT, payload, NULL);
}

// The offer's fmtp parameters for one payload. GStreamer's SDP caps rewrite some of them,
// such as H.264 profile-level-id, so read them as offered.
static GstStructure *fmtp(const GstSDPMedia *media, int payload)
{
    GstStructure *params = gst_structure_new_empty("fmtp");
    for (unsigned i = 0; i < gst_sdp_media_attributes_len(media); ++i) {
        const GstSDPAttribute *attribute = gst_sdp_media_get_attribute(media, i);
        char *end;
        if (g_strcmp0(attribute->key, "fmtp") != 0 || !attribute->value ||
            g_ascii_strtoll(attribute->value, &end, 10) != payload || *end != ' ')
            continue;
        g_auto(GStrv) pairs = g_strsplit(end + 1, ";", -1);
        for (char **pair = pairs; *pair; ++pair) {
            char *separator = strchr(*pair, '=');
            if (!separator)
                continue;
            *separator = '\0';
            g_autofree char *key = g_ascii_strdown(g_strstrip(*pair), -1);
            gst_structure_set(params, key, G_TYPE_STRING, g_strstrip(separator + 1), NULL);
        }
    }
    return params;
}

static GstCaps *offer_codec(const struct rtc *rtc, const GstSDPMedia *media)
{
    if (g_strcmp0(gst_sdp_media_get_media(media), "video") != 0)
        return NULL;
    for (unsigned i = 0; i < gst_sdp_media_formats_len(media); ++i) {
        int payload = number(gst_sdp_media_get_format(media, i), 127);
        if (payload < 0)
            continue;
        g_autoptr(GstCaps) offered = gst_sdp_media_get_caps_from_media(media, payload);
        if (!offered || gst_caps_is_empty(offered))
            continue;
        const GstStructure *values = gst_caps_get_structure(offered, 0);
        const char *encoding = gst_structure_get_string(values, "encoding-name");
        int rate;
        if (!gst_structure_get_int(values, "clock-rate", &rate) || rate != 90000 || !encoding ||
            g_ascii_strcasecmp(encoding, rtc->h264 ? "H264" : "H265") != 0)
            continue;
        g_autoptr(GstStructure) params = fmtp(media, payload);
        g_autoptr(GstCaps) caps = rtp_caps(rtc, payload);
        // webrtcbin matches the offer's caps, which name the offered profile.
        const char *profile_name = gst_structure_get_string(values, "profile");
        if (profile_name)
            gst_caps_set_simple(caps, "profile", G_TYPE_STRING, profile_name, NULL);
        if (rtc->h264) {
            const char *profile_level = gst_structure_get_string(params, "profile-level-id");
            const char *packetization = gst_structure_get_string(params, "packetization-mode");
            if (g_strcmp0(packetization, "1") != 0 || !high_profile(profile_level))
                continue;
            gst_caps_set_simple(caps, "packetization-mode", G_TYPE_STRING, "1",
                "profile-level-id", G_TYPE_STRING, profile_level, NULL);
            const char *asymmetry = gst_structure_get_string(params, "level-asymmetry-allowed");
            if (g_strcmp0(asymmetry, "1") == 0)
                gst_caps_set_simple(caps, "level-asymmetry-allowed", G_TYPE_STRING, "1", NULL);
        } else {
            const char *profile = gst_structure_get_string(params, "profile-id");
            const char *tx_mode = gst_structure_get_string(params, "tx-mode");
            if ((profile && strcmp(profile, "1") != 0) || (tx_mode && g_ascii_strcasecmp(tx_mode, "SRST") != 0))
                continue;
            if (profile)
                gst_caps_set_simple(caps, "profile-id", G_TYPE_STRING, "1", NULL);
            const char *tier = gst_structure_get_string(params, "tier-flag");
            const char *level = gst_structure_get_string(params, "level-id");
            if (tier)
                gst_caps_set_simple(caps, "tier-flag", G_TYPE_STRING, tier, NULL);
            if (level)
                gst_caps_set_simple(caps, "level-id", G_TYPE_STRING, level, NULL);
            if (tx_mode)
                gst_caps_set_simple(caps, "tx-mode", G_TYPE_STRING, "SRST", NULL);
        }
        return g_steal_pointer(&caps);
    }
    return NULL;
}

static bool bundled(const GstSDPMessage *sdp, unsigned tracks)
{
    if (tracks == 1)
        return true;
    const char *group = gst_sdp_message_get_attribute_val(sdp, "group");
    if (!group)
        return false;
    g_auto(GStrv) fields = g_strsplit(group, " ", tracks + 2);
    if (g_strv_length(fields) != tracks + 1 || strcmp(fields[0], "BUNDLE") != 0)
        return false;
    for (unsigned i = 0; i < tracks; ++i) {
        const GstSDPMedia *media = gst_sdp_message_get_media(sdp, i);
        if (g_strcmp0(gst_sdp_media_get_attribute_val(media, "mid"), fields[i + 1]) != 0)
            return false;
    }
    return true;
}

static void send_unsynced(GstBin *bin G_GNUC_UNUSED, GstElement *element, gpointer data G_GNUC_UNUSED)
{
    GstElementFactory *factory = gst_element_get_factory(element);
    // The camera already paces live access units, which keep their capture timestamps.
    // Syncing them to the pipeline clock would hold fresh media and back up the pipe.
    if (factory && g_str_equal(GST_OBJECT_NAME(factory), "clocksync"))
        g_object_set(element, "sync", FALSE, NULL);
}

static gboolean set_buffer_payload_type(GstBuffer **buffer, guint index G_GNUC_UNUSED, gpointer data)
{
    *buffer = gst_buffer_make_writable(*buffer);
    GstRTPBuffer rtp = GST_RTP_BUFFER_INIT;
    if (gst_rtp_buffer_map(*buffer, GST_MAP_WRITE, &rtp)) {
        gst_rtp_buffer_set_payload_type(&rtp, (guint8)GPOINTER_TO_UINT(data));
        gst_rtp_buffer_unmap(&rtp);
    }
    return TRUE;
}

// RTP payloaders only accept payload types from 96, but browsers also offer lower dynamic
// ones, so stamp the negotiated type onto each packet. capssetter already advertises it.
static GstPadProbeReturn set_payload_type(GstPad *pad G_GNUC_UNUSED, GstPadProbeInfo *info, gpointer data)
{
    if (info->type & GST_PAD_PROBE_TYPE_BUFFER_LIST) {
        GstBufferList *list = gst_buffer_list_make_writable(GST_PAD_PROBE_INFO_BUFFER_LIST(info));
        gst_buffer_list_foreach(list, set_buffer_payload_type, data);
        GST_PAD_PROBE_INFO_DATA(info) = list;
    } else {
        GstBuffer *buffer = GST_PAD_PROBE_INFO_BUFFER(info);
        set_buffer_payload_type(&buffer, 0, data);
        GST_PAD_PROBE_INFO_DATA(info) = buffer;
    }
    return GST_PAD_PROBE_OK;
}

static bool setup_peer(struct rtc *rtc, const GstSDPMessage *offer, unsigned port)
{
    g_autoptr(GString) pipeline = g_string_new("webrtcbin name=peer bundle-policy=max-bundle latency=0");
    g_autoptr(GPtrArray) preferences = g_ptr_array_new_with_free_func((GDestroyNotify)gst_caps_unref);
    guint32 first_ssrc = (g_random_int() & G_MAXINT) + 1;
    const char *codec = rtc->h264 ? "264" : "265";
    for (unsigned i = 0; i < rtc->track_count; ++i) {
        const GstSDPMedia *media = gst_sdp_message_get_media(offer, i);
        GstCaps *caps = offer_codec(rtc, media);
        if (!caps)
            return fail(rtc->h264 ? "WebRTC offer needs H.264 High with packetization-mode 1"
                                  : "WebRTC offer needs HEVC Main in single-stream transmission mode");
        g_ptr_array_add(preferences, caps);
        const GstStructure *format = gst_caps_get_structure(caps, 0);
        gst_structure_get_int(format, "payload", &rtc->tracks[i].payload);
        rtc->tracks[i].ssrc = first_ssrc + i;
        g_string_append_printf(pipeline,
            " fdsrc fd=%d is-live=true ! gdpdepay "
            "! rtph%spay name=pay%u config-interval=-1 ssrc=%u aggregate-mode=zero-latency",
            rtc->tracks[i].fd, codec, i, rtc->tracks[i].ssrc);
        // Answer with the offered payload type and fmtp values. GStreamer compares them
        // literally, and the payloader otherwise advertises the encoder's own profile and level.
        static const char *const fmtp[] = { "profile-level-id", "profile", "profile-id", "tier-flag", "level-id" };
        g_autoptr(GString) setter = g_string_new(NULL);
        g_string_printf(setter, "application/x-rtp,payload=(int)%d", rtc->tracks[i].payload);
        for (size_t f = 0; f < G_N_ELEMENTS(fmtp); ++f) {
            const char *value = gst_structure_get_string(format, fmtp[f]);
            if (value)
                g_string_append_printf(setter, ",%s=(string)%s", fmtp[f], value);
        }
        g_string_append_printf(pipeline, " ! capssetter caps=\"%s\"", setter->str);
        g_string_append_printf(pipeline, " ! peer.sink_%u", i);
    }
    g_autoptr(GError) failure = NULL;
    rtc->pipeline = gst_parse_launch_full(pipeline->str, NULL, GST_PARSE_FLAG_FATAL_ERRORS, &failure);
    if (!rtc->pipeline)
        return fail(failure ? failure->message : "could not create the RTP pipeline");
    rtc->peer = gst_bin_get_by_name(GST_BIN(rtc->pipeline), "peer");
    g_signal_connect(rtc->peer, "element-added", G_CALLBACK(send_unsynced), NULL);
    for (unsigned i = 0; i < rtc->track_count; ++i) {
        g_autofree char *name = g_strdup_printf("pay%u", i);
        g_autoptr(GstElement) payloader = gst_bin_get_by_name(GST_BIN(rtc->pipeline), name);
        g_autoptr(GstPad) output = gst_element_get_static_pad(payloader, "src");
        gst_pad_add_probe(output, GST_PAD_PROBE_TYPE_BUFFER | GST_PAD_PROBE_TYPE_BUFFER_LIST, set_payload_type,
                          GUINT_TO_POINTER(rtc->tracks[i].payload), NULL);
    }

    g_autoptr(GstWebRTCICE) ice = NULL;
    g_object_get(rtc->peer, "ice-agent", &ice, NULL);
    if (!ice ||
        !g_object_class_find_property(G_OBJECT_GET_CLASS(ice), "ice-tcp") ||
        !g_object_class_find_property(G_OBJECT_GET_CLASS(ice), "min-rtp-port") ||
        !g_object_class_find_property(G_OBJECT_GET_CLASS(ice), "max-rtp-port"))
        return fail("WebRTC ICE agent cannot enforce the leased UDP port");
    g_object_set(ice, "ice-tcp", FALSE, "min-rtp-port", port, "max-rtp-port", port, NULL);
    // Direct LAN peers use the leased port. Router discovery delays ICE on the appliance.
    if (g_object_class_find_property(G_OBJECT_GET_CLASS(ice), "agent")) {
        g_autoptr(GObject) agent = NULL;
        g_object_get(ice, "agent", &agent, NULL);
        if (agent && g_object_class_find_property(G_OBJECT_GET_CLASS(agent), "upnp"))
            g_object_set(agent, "upnp", FALSE, NULL);
    }

    for (unsigned i = 0; i < rtc->track_count; ++i) {
        g_autofree char *name = g_strdup_printf("sink_%u", i);
        GstPad *pad = rtc->tracks[i].peer_pad = gst_element_get_static_pad(rtc->peer, name);
        if (!pad)
            return fail("could not request a WebRTC sink pad");
        g_autoptr(GstWebRTCRTPTransceiver) transceiver = NULL;
        g_object_get(pad, "transceiver", &transceiver, NULL);
        if (!transceiver)
            return fail("could not create a WebRTC video transceiver");
        g_object_set(transceiver, "direction", GST_WEBRTC_RTP_TRANSCEIVER_DIRECTION_SENDONLY,
            "codec-preferences", g_ptr_array_index(preferences, i), NULL);
    }
    rtc->bus = gst_element_get_bus(rtc->pipeline);
    if (gst_element_set_state(rtc->pipeline, GST_STATE_PLAYING) == GST_STATE_CHANGE_FAILURE)
        return check_bus(rtc, 0) && fail("could not start the WebRTC media pipeline");
    return true;
}

static void promise_changed(GstPromise *promise, gpointer data)
{
    g_async_queue_push(data, promise);
}

static bool request(struct rtc *rtc, const char *action, gpointer argument,
                    GstWebRTCSessionDescription **answer, gint64 deadline)
{
    g_autoptr(GAsyncQueue) replies = g_async_queue_new();
    g_autoptr(GstPromise) promise = gst_promise_new_with_change_func(
        promise_changed, g_async_queue_ref(replies), (GDestroyNotify)g_async_queue_unref);
    g_signal_emit_by_name(rtc->peer, action, argument, promise);
    if (!g_async_queue_timeout_pop(replies, MAX(0, deadline - g_get_monotonic_time())))
        gst_promise_interrupt(promise);
    if (gst_promise_wait(promise) == GST_PROMISE_RESULT_REPLIED) {
        const GstStructure *reply = gst_promise_get_reply(promise);
        const GValue *failure = reply ? gst_structure_get_value(reply, "error") : NULL;
        if (!failure) {
            if (!answer || (reply &&
                gst_structure_get(reply, "answer", GST_TYPE_WEBRTC_SESSION_DESCRIPTION, answer, NULL)))
                return true;
        } else if (G_VALUE_HOLDS(failure, G_TYPE_ERROR)) {
            const GError *error = g_value_get_boxed(failure);
            fprintf(stderr, "%s: %s\n", action, error->message);
        }
    }
    fprintf(stderr, "WebRTC %s did not complete\n", action);
    return false;
}

static bool verify_candidate(const GstSDPMedia *media, unsigned port)
{
    for (unsigned i = 0; i < gst_sdp_media_attributes_len(media); ++i) {
        const GstSDPAttribute *attr = gst_sdp_media_get_attribute(media, i);
        if (g_strcmp0(attr->key, "candidate") != 0 || !attr->value)
            continue;
        g_auto(GStrv) fields = g_strsplit(attr->value, " ", 8);
        if (g_strv_length(fields) >= 8 && g_ascii_strcasecmp(fields[2], "udp") == 0 &&
            number(fields[5], 65535) == (int)port)
            return true;
    }
    return false;
}

static bool write_answer(struct rtc *rtc, int fd, unsigned port, gint64 deadline)
{
    GstWebRTCICEGatheringState state = GST_WEBRTC_ICE_GATHERING_STATE_NEW;
    while (!stopped && check_bus(rtc, 20 * GST_MSECOND) && g_get_monotonic_time() < deadline) {
        g_object_get(rtc->peer, "ice-gathering-state", &state, NULL);
        if (state == GST_WEBRTC_ICE_GATHERING_STATE_COMPLETE)
            break;
    }
    if (state != GST_WEBRTC_ICE_GATHERING_STATE_COMPLETE)
        return fail("WebRTC UDP ICE gathering did not complete");

    g_autoptr(GstWebRTCSessionDescription) answer = NULL;
    g_object_get(rtc->peer, "local-description", &answer, NULL);
    if (!answer)
        return fail("GStreamer did not return a WebRTC answer");
    bool expected_tracks = gst_sdp_message_medias_len(answer->sdp) == rtc->track_count &&
        bundled(answer->sdp, rtc->track_count);
    bool candidate = false;
    for (unsigned i = 0; expected_tracks && i < rtc->track_count; ++i) {
        const GstSDPMedia *media = gst_sdp_message_get_media(answer->sdp, i);
        g_autoptr(GstCaps) codec = offer_codec(rtc, media);
        expected_tracks = codec && gst_sdp_media_get_attribute_val(media, "sendonly") != NULL;
        candidate |= verify_candidate(media, port);
    }
    g_autofree gchar *text = expected_tracks && candidate ? gst_sdp_message_as_text(answer->sdp) : NULL;
    if (!text)
        return fail("WebRTC answer did not accept all camera tracks on the leased UDP port");
    size_t length = strlen(text);
    if (length == 0 || length > MAX_SDP)
        return fail("WebRTC answer exceeded its size limit");
    return dprintf(fd, "%s", text) == (int)length || fail("could not send WebRTC answer");
}

static bool track_caps_ready(const struct rtc *rtc)
{
    for (unsigned i = 0; i < rtc->track_count; ++i) {
        const struct track *track = &rtc->tracks[i];
        g_autoptr(GstCaps) caps = gst_pad_get_current_caps(track->peer_pad);
        guint32 ssrc = 0;
        if (!caps || !gst_structure_get_uint(gst_caps_get_structure(caps, 0), "ssrc", &ssrc) || ssrc != track->ssrc)
            return false;
    }
    return true;
}

static bool wait_for_media_caps(struct rtc *rtc, gint64 deadline)
{
    while (!stopped && g_get_monotonic_time() < deadline && check_bus(rtc, 10 * GST_MSECOND)) {
        if (track_caps_ready(rtc))
            return true;
    }
    return fail("WebRTC tracks did not produce RTP caps for negotiation");
}

static bool negotiate(struct rtc *rtc, int fd, unsigned port)
{
    guint8 text[MAX_SDP + 1];
    size_t length = fread(text, 1, sizeof(text), stdin);
    if (ferror(stdin) || length == 0 || length > MAX_SDP)
        return fail("invalid WebRTC offer length");
    gint64 deadline = g_get_monotonic_time() + SIGNAL_TIMEOUT;
    g_autoptr(GstSDPMessage) message = NULL;
    gst_sdp_message_new(&message);
    if (memchr(text, 0, length) ||
        gst_sdp_message_parse_buffer(text, length, message) != GST_SDP_OK ||
        gst_sdp_message_medias_len(message) != rtc->track_count || !bundled(message, rtc->track_count))
        return fail("invalid WebRTC offer, camera track count or BUNDLE group");
    g_autoptr(GstWebRTCSessionDescription) offer = gst_webrtc_session_description_new(
        GST_WEBRTC_SDP_TYPE_OFFER, g_steal_pointer(&message));
    if (!setup_peer(rtc, offer->sdp, port) || !request(rtc, "set-remote-description", offer, NULL, deadline))
        return false;

    // Wait for the real payloader caps so the bundled answer contains each SSRC.
    g_autoptr(GstWebRTCSessionDescription) answer = NULL;
    return wait_for_media_caps(rtc, deadline) &&
        request(rtc, "create-answer", NULL, &answer, deadline) &&
        request(rtc, "set-local-description", answer, NULL, deadline) &&
        write_answer(rtc, fd, port, deadline);
}

int main(int argc, char **argv)
{
    if (argc < 4 || argc > 3 + MAX_TRACKS) {
        fail("usage: zed-x-rtc PORT h264|h265 FIFO ...");
        return EXIT_FAILURE;
    }
    int port = number(argv[1], 65535);
    unsigned tracks = (unsigned)(argc - 3);
    bool h264 = strcmp(argv[2], "h264") == 0;
    if (port <= 0 || (!h264 && strcmp(argv[2], "h265") != 0)) {
        fail("invalid WebRTC port, codec or track count");
        return EXIT_FAILURE;
    }
    install_signal_handlers();

    // GStreamer and child plugin scanners must not write to the signaling pipe.
    int answer_fd = fcntl(STDOUT_FILENO, F_DUPFD_CLOEXEC, 3);
    if (answer_fd < 0 || dup2(STDERR_FILENO, STDOUT_FILENO) < 0) {
        fail("could not isolate the WebRTC answer pipe");
        return EXIT_FAILURE;
    }
    gst_init(NULL, NULL);
    struct rtc rtc = {.h264 = h264, .track_count = tracks};
    for (unsigned i = 0; i < tracks; ++i) {
        rtc.tracks[i].fd = open(argv[i + 3], O_RDONLY | O_NONBLOCK | O_CLOEXEC);
        if (rtc.tracks[i].fd < 0) {
            perror("open WebRTC media pipe");
            return EXIT_FAILURE;
        }
    }
    bool running = negotiate(&rtc, answer_fd, (unsigned)port);
    close(answer_fd);
    while (running && !stopped)
        running = check_bus(&rtc, 100 * GST_MSECOND);
    // Process exit frees the rest; NULL state closes ICE and DTLS cleanly.
    if (rtc.pipeline)
        gst_element_set_state(rtc.pipeline, GST_STATE_NULL);
    return stopped ? EXIT_SUCCESS : EXIT_FAILURE;
}
