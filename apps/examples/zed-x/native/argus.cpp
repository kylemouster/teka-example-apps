// Argus/ISP capture into the Jetson hardware encoder without CPU pixel copies.
//
//   zed-x-argus modes
//     One JSON line per Argus sensor with its module GUID and modes.
//   zed-x-argus capture GUID WIDTH HEIGHT FPS h264|h265|x264
//     Encoded access units as GStreamer data protocol on stdout. Each
//     buffer's PTS is the sensor timestamp. x264 is H.264 in software, for
//     the Orin Nano, which has no NVENC.

#include <Argus/Argus.h>
#include <EGL/egl.h>
#include <fcntl.h>
#include <gst/app/gstappsrc.h>
#include <gst/video/video.h>
#include <nvbufsurface.h>
#include <unistd.h>

#include <algorithm>
#include <array>
#include <cinttypes>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <stdexcept>
#include <string>
#include <vector>

#include "../media-process.h"

using namespace Argus;

namespace {

constexpr gint64 FIRST_FRAME_DEADLINE = 9 * G_TIME_SPAN_SECOND;
constexpr gint64 FRAME_DEADLINE = 2 * G_TIME_SPAN_SECOND;
// Leave Argus room to capture while the encoder holds the other surfaces.
constexpr unsigned SURFACES = 12, ARGUS_RESERVE = 3;

void require(bool ok, const char *operation)
{
    if (!ok)
        throw std::runtime_error(operation);
}

struct Surface {
    NvBufSurface *image = nullptr;
    GAsyncQueue *returned = nullptr;
    UniqueObj<Buffer> buffer;
    bool mapped = false;

    ~Surface()
    {
        buffer.reset();
        if (mapped)
            NvBufSurfaceUnMapEglImage(image, 0);
        if (image)
            NvBufSurfaceDestroy(image);
    }

    static void release(void *data)
    {
        auto *surface = static_cast<Surface *>(data);
        g_async_queue_push(surface->returned, surface);
    }
};

// The device tree's camera-platform module index, as Argus reports it in the UUID.
unsigned module_guid(CameraDevice *device)
{
    const auto *properties = interface_cast<ICameraProperties>(device);
    require(properties, "read Argus sensor properties");
    const auto uuid = properties->getUUID();
    uint64_t node = 0;
    for (const auto byte : uuid.node)
        node = (node << 8) | byte;
    return static_cast<unsigned>((node << 16) | uuid.clock_seq);
}

std::vector<CameraDevice *> sensors(ICameraProvider *provider)
{
    std::vector<CameraDevice *> devices;
    require(provider->getCameraDevices(&devices) == STATUS_OK, "enumerate Argus sensors");
    return devices;
}

std::vector<SensorMode *> sensor_modes(CameraDevice *device)
{
    const auto *properties = interface_cast<ICameraProperties>(device);
    std::vector<SensorMode *> modes;
    require(properties && properties->getAllSensorModes(&modes) == STATUS_OK, "enumerate Argus modes");
    return modes;
}

unsigned rate(uint64_t frame_ns)
{
    return static_cast<unsigned>((GST_SECOND + frame_ns / 2) / frame_ns);
}

int list_modes(ICameraProvider *provider)
{
    for (auto *device : sensors(provider)) {
        std::string modes;
        for (auto *mode : sensor_modes(device)) {
            const auto *native = interface_cast<ISensorMode>(mode);
            if (!native || native->getSensorModeType() != SENSOR_MODE_TYPE_BAYER)
                continue;
            const auto size = native->getResolution();
            const auto duration = native->getFrameDurationRange();
            if (!duration.min() || duration.max() < duration.min())
                continue;
            if (!modes.empty())
                modes += ',';
            modes += "{\"width\":" + std::to_string(size.width()) + ",\"height\":" + std::to_string(size.height()) +
                ",\"min_fps\":" + std::to_string(rate(duration.max())) +
                ",\"max_fps\":" + std::to_string(rate(duration.min())) + '}';
        }
        std::printf("{\"guid\":%u,\"modes\":[%s]}\n", module_guid(device), modes.c_str());
    }
    return std::fflush(stdout) == 0 ? EXIT_SUCCESS : EXIT_FAILURE;
}

CameraDevice *find_sensor(ICameraProvider *provider, unsigned guid)
{
    for (auto *device : sensors(provider))
        if (module_guid(device) == guid)
            return device;
    throw std::runtime_error("no Argus sensor matches the camera module");
}

std::pair<SensorMode *, uint64_t> find_mode(CameraDevice *device, unsigned width, unsigned height, unsigned fps)
{
    const auto period = gst_util_uint64_scale_round(1, GST_SECOND, fps);
    for (auto *mode : sensor_modes(device)) {
        const auto *native = interface_cast<ISensorMode>(mode);
        if (!native)
            continue;
        const auto size = native->getResolution();
        const auto duration = native->getFrameDurationRange();
        if (size.width() != width || size.height() != height || !duration.min())
            continue;
        const auto frame_ns = std::clamp<uint64_t>(period, duration.min(), duration.max());
        if (rate(frame_ns) == fps)
            return {mode, frame_ns};
    }
    throw std::runtime_error("Argus does not expose the selected camera mode");
}

// Encoder settings validated on the Orin NX at 1920x1200 and 60 fps.
std::string encoder(const char *codec, unsigned width, unsigned height, unsigned fps)
{
    const bool h264 = std::strcmp(codec, "h265") != 0;
    // A viewer's sender bundles every feed into one SRTP transport, which sustains about
    // 65 Mb/s on the Orin NX. Four feeds at these rates keep every viewer at full frame rate.
    const uint64_t peak = h264 ? 12'000'000 : 9'000'000;
    const auto bitrate = std::max<uint64_t>(4'000'000, peak * width * height * fps / (1920ull * 1200 * 60));
    // align_keyframes() places the keyframes. Forcing one does not restart the encoder's own
    // interval, so keep that rare; it only backs up the probe.
    const auto keyframes = std::to_string(fps * 60);
    const std::string parse = h264 ? "h264parse ! video/x-h264,stream-format=avc,alignment=au"
                                   : "h265parse ! video/x-h265,stream-format=hvc1,alignment=au";
    if (std::strcmp(codec, "x264") == 0)
        // The ISP writes full-range BT.601. Matching nvvidconv's input and output keeps VIC a
        // copy into pitch-linear NV12, x264's internal layout, and capssetter tags the true
        // range so decoders do not stretch it again. Zero latency disables lookahead and
        // B-frames and uses sliced threads, so frames leave as they arrive.
        return "nvvidconv ! video/x-raw,format=NV12,colorimetry=bt601 ! capssetter caps=video/x-raw,colorimetry=1:4:5:1 "
               "! x264enc name=encoder speed-preset=ultrafast tune=zerolatency bitrate=" +
            std::to_string(bitrate / 1000) + " key-int-max=" + keyframes + " ! " + parse;
    std::string element = h264 ? "nvv4l2h264enc name=encoder profile=4 num-B-Frames=0 poc-type=2" : "nvv4l2h265enc name=encoder";
    if (h264) {
        // Row-aligned slices let software decoders parallelize full-rate frames.
        const auto rows = (height + 15) / 16;
        element += " slice-header-spacing=" + std::to_string((width + 15) / 16 * ((rows + 4) / 5));
    }
    return element + " control-rate=1 maxperf-enable=true preset-level=1 output-io-mode=dmabuf-import" +
        " bitrate=" + std::to_string(bitrate) + " iframeinterval=" + keyframes + " idrinterval=" + keyframes +
        " insert-sps-pps=true insert-vui=true ! " + parse;
}

// Keyframes twice a second let viewers join quickly. Placing them on the shared sensor clock
// aligns them across frame-synchronized sensors, so a recording seeks cleanly on every track.
// The probe runs in the streaming thread just before the encoder takes the frame. NVENC
// ignores GstForceKeyUnit events but applies force-IDR to the next frame it queues; x264enc
// applies the event to the frame that follows it.
GstPadProbeReturn align_keyframes(GstPad *pad, GstPadProbeInfo *info, gpointer data)
{
    auto *group = static_cast<uint64_t *>(data);
    const auto *frame = GST_PAD_PROBE_INFO_BUFFER(info);
    const auto frame_ns = GST_BUFFER_DURATION(frame);
    const auto current = (GST_BUFFER_PTS(frame) + frame_ns / 2) / frame_ns * frame_ns / (GST_SECOND / 2);
    if (current != *group) {
        *group = current;
        g_autoptr(GstElement) encoder = gst_pad_get_parent_element(pad);
        if (g_signal_lookup("force-IDR", G_OBJECT_TYPE(encoder)))
            g_signal_emit_by_name(encoder, "force-IDR");
        else
            gst_pad_send_event(pad, gst_video_event_new_downstream_force_key_unit(
                                        GST_CLOCK_TIME_NONE, GST_CLOCK_TIME_NONE, GST_CLOCK_TIME_NONE, false, 0));
    }
    return GST_PAD_PROBE_OK;
}

// x264enc offsets its segment and timestamps by up to 1000 hours to keep DTS positive, a
// different offset per feed. Running time in that segment is the sensor timestamp again.
GstPadProbeReturn restore_sensor_time(GstPad *, GstPadProbeInfo *info, gpointer data)
{
    auto *segment = static_cast<GstSegment *>(data);
    if (info->type & GST_PAD_PROBE_TYPE_BUFFER) {
        auto *frame = gst_buffer_make_writable(GST_PAD_PROBE_INFO_BUFFER(info));
        GST_BUFFER_PTS(frame) = gst_segment_to_running_time(segment, GST_FORMAT_TIME, GST_BUFFER_PTS(frame));
        GST_BUFFER_DTS(frame) = gst_segment_to_running_time(segment, GST_FORMAT_TIME, GST_BUFFER_DTS(frame));
        GST_PAD_PROBE_INFO_DATA(info) = frame;
    } else if (auto *event = GST_PAD_PROBE_INFO_EVENT(info); GST_EVENT_TYPE(event) == GST_EVENT_SEGMENT) {
        gst_event_copy_segment(event, segment);
        GstSegment sensor;
        gst_segment_init(&sensor, GST_FORMAT_TIME);
        gst_event_unref(event);
        GST_PAD_PROBE_INFO_DATA(info) = gst_event_new_segment(&sensor);
    }
    return GST_PAD_PROBE_OK;
}

GstElement *encoder_pipeline(const char *codec, unsigned width, unsigned height, unsigned fps, int output)
{
    // GDP carries no corrupted flag, so drop those buffers before serialization.
    const auto description = "appsrc name=capture format=time is-live=true ! " + encoder(codec, width, height, fps) +
        " ! identity drop-buffer-flags=corrupted ! gdppay crc-header=false ! fdsink sync=false fd=" +
        std::to_string(output);
    g_autoptr(GError) error = nullptr;
    auto *pipeline = gst_parse_launch(description.c_str(), &error);
    if (error) {
        gst_clear_object(&pipeline);
        throw std::runtime_error(error->message);
    }
    g_autoptr(GstElement) source = gst_bin_get_by_name(GST_BIN(pipeline), "capture");
    // The ISP writes full-range BT.601 whatever the surface format says. NVENC copies these caps
    // into the stream's VUI; the x264 path converts as bt601 and retags after VIC.
    g_autoptr(GstCaps) caps = gst_caps_new_simple("video/x-raw", "format", G_TYPE_STRING, "NV12",
        "width", G_TYPE_INT, static_cast<int>(width), "height", G_TYPE_INT, static_cast<int>(height),
        "framerate", GST_TYPE_FRACTION, static_cast<int>(fps), 1, "colorimetry", G_TYPE_STRING,
        std::strcmp(codec, "x264") == 0 ? "bt601" : "1:4:5:1",
        "pixel-aspect-ratio", GST_TYPE_FRACTION, 1, 1, nullptr);
    gst_caps_set_features(caps, 0, gst_caps_features_new("memory:NVMM", nullptr));
    gst_app_src_set_caps(GST_APP_SRC(source), caps);
    g_autoptr(GstElement) encoder = gst_bin_get_by_name(GST_BIN(pipeline), "encoder");
    g_autoptr(GstPad) input = gst_element_get_static_pad(encoder, "sink");
    gst_pad_add_probe(input, GST_PAD_PROBE_TYPE_BUFFER, align_keyframes, new uint64_t(UINT64_MAX),
                      [](gpointer group) { delete static_cast<uint64_t *>(group); });
    g_autoptr(GstPad) encoded = gst_element_get_static_pad(encoder, "src");
    const auto types = static_cast<GstPadProbeType>(GST_PAD_PROBE_TYPE_BUFFER | GST_PAD_PROBE_TYPE_EVENT_DOWNSTREAM);
    gst_pad_add_probe(encoded, types, restore_sensor_time, gst_segment_new(),
                      [](gpointer data) { gst_segment_free(static_cast<GstSegment *>(data)); });
    return pipeline;
}

bool submit(GstAppSrc *source, Surface *surface, uint64_t sensor_ns, uint64_t frame_ns)
{
    auto *frame = gst_buffer_new_wrapped_full(GST_MEMORY_FLAG_READONLY, surface->image, sizeof(*surface->image), 0,
                                              sizeof(*surface->image), surface, Surface::release);
    GST_BUFFER_PTS(frame) = sensor_ns;
    GST_BUFFER_DURATION(frame) = frame_ns;
    return gst_app_src_push_buffer(source, frame) == GST_FLOW_OK;
}

bool capture(ICameraProvider *provider, GstElement *pipeline, unsigned guid, unsigned width, unsigned height,
             unsigned fps, EGLDisplay display)
{
    g_autoptr(GstBus) bus = gst_element_get_bus(pipeline);
    g_autoptr(GstElement) appsrc = gst_bin_get_by_name(GST_BIN(pipeline), "capture");
    auto *encoder = GST_APP_SRC(appsrc);
    auto *device = find_sensor(provider, guid);
    const auto [mode, frame_ns] = find_mode(device, width, height, fps);
    UniqueObj<CaptureSession> session(provider->createCaptureSession(device));
    auto *capture = interface_cast<ICaptureSession>(session);
    require(capture, "open Argus capture session");

    UniqueObj<OutputStreamSettings> config(capture->createOutputStreamSettings(STREAM_TYPE_BUFFER));
    auto *stream_settings = interface_cast<IOutputStreamSettings>(config);
    auto *buffer_settings = interface_cast<IBufferOutputStreamSettings>(config);
    require(stream_settings && buffer_settings, "configure an Argus buffer stream");
    require(stream_settings->setCameraDevice(device) == STATUS_OK, "assign the Argus sensor");
    require(buffer_settings->setBufferType(BUFFER_TYPE_EGL_IMAGE) == STATUS_OK, "enable Argus EGL images");
    buffer_settings->setMetadataEnable(true);
    UniqueObj<OutputStream> stream(capture->createOutputStream(config.get()));
    auto *queue = interface_cast<IBufferOutputStream>(stream);
    require(queue, "open the Argus buffer stream");
    UniqueObj<BufferSettings> settings(queue->createBufferSettings());
    auto *image = interface_cast<IEGLImageBufferSettings>(settings);
    require(image && image->setEGLDisplay(display) == STATUS_OK, "configure Argus EGL display");

    g_autoptr(GAsyncQueue) returned = g_async_queue_new();
    std::array<Surface, SURFACES> surfaces;
    NvBufSurfaceAllocateParams allocation{};
    allocation.params.width = width;
    allocation.params.height = height;
    allocation.params.colorFormat = NVBUF_COLOR_FORMAT_NV12;
    allocation.params.layout = NVBUF_LAYOUT_BLOCK_LINEAR;
    allocation.params.memType = NVBUF_MEM_SURFACE_ARRAY;
    allocation.memtag = NvBufSurfaceTag_CAMERA;
    for (auto &surface : surfaces) {
        require(NvBufSurfaceAllocate(&surface.image, 1, &allocation) == 0, "allocate an ISP surface");
        surface.image->numFilled = 1;
        require(NvBufSurfaceMapEglImage(surface.image, 0) == 0, "map the ISP surface as EGL");
        surface.mapped = true;
        surface.returned = returned;
        require(image->setEGLImage(surface.image->surfaceList[0].mappedAddr.eglImage) == STATUS_OK,
                "supply the ISP EGL image");
        surface.buffer.reset(queue->createBuffer(settings.get()));
        auto *buffer = interface_cast<IBuffer>(surface.buffer);
        require(buffer, "create the Argus buffer");
        buffer->setClientData(&surface);
        require(queue->releaseBuffer(surface.buffer.get()) == STATUS_OK, "prime the Argus buffer queue");
    }

    UniqueObj<Request> request(capture->createRequest(CAPTURE_INTENT_VIDEO_RECORD));
    auto *video = interface_cast<IRequest>(request);
    require(video && video->enableOutputStream(stream.get()) == STATUS_OK, "enable Argus capture output");
    auto *source = interface_cast<ISourceSettings>(video->getSourceSettings());
    require(source && source->setSensorMode(mode) == STATUS_OK &&
                source->setFrameDurationRange(Range<uint64_t>(frame_ns)) == STATUS_OK,
            "set Argus camera timing");
    require(capture->repeat(request.get()) == STATUS_OK, "start repeating Argus capture");

    const auto stop = [&] {
        capture->stopRepeat();
        gst_element_set_state(pipeline, GST_STATE_NULL);
        while (auto *done = static_cast<Surface *>(g_async_queue_try_pop(returned)))
            queue->releaseBuffer(done->buffer.get());
        if (capture->waitForIdle(3'000'000'000) != STATUS_OK) {
            capture->cancelRequests();
            if (capture->waitForIdle(1'000'000'000) != STATUS_OK) {
                std::fputs("Argus did not release its capture session\n", stderr);
                std::_Exit(EXIT_FAILURE);
            }
        }
    };
    bool ok = true;
    try {
        unsigned pending = 0;
        auto deadline = g_get_monotonic_time() + FIRST_FRAME_DEADLINE;
        while (!stopped && (ok = check_pipeline(bus, 0, "encoder stopped before capture finished"))) {
            const bool full = pending >= SURFACES - ARGUS_RESERVE;
            auto *done = static_cast<Surface *>(full ? g_async_queue_timeout_pop(returned, 50 * G_TIME_SPAN_MILLISECOND)
                                                     : g_async_queue_try_pop(returned));
            for (; done; done = static_cast<Surface *>(g_async_queue_try_pop(returned))) {
                require(queue->releaseBuffer(done->buffer.get()) == STATUS_OK, "recycle the ISP surface");
                --pending;
            }
            require(g_get_monotonic_time() < deadline, "timed out waiting for an ISP frame");
            if (pending >= SURFACES - ARGUS_RESERVE)
                continue;
            Status status;
            auto *frame = interface_cast<IBuffer>(queue->acquireBuffer(100'000'000, &status));
            if (!frame && status == STATUS_TIMEOUT)
                continue;
            require(frame, "acquire Argus camera frame");
            const auto *metadata = interface_cast<const ICaptureMetadata>(frame->getMetadata());
            auto *surface = static_cast<Surface *>(const_cast<void *>(frame->getClientData()));
            require(metadata && surface && metadata->getSensorTimestamp() != 0, "read ISP sensor timestamp");
            ++pending;
            require(submit(encoder, surface, metadata->getSensorTimestamp(), frame_ns),
                    "submit ISP frame to the encoder");
            deadline = g_get_monotonic_time() + FRAME_DEADLINE;
        }
    } catch (...) {
        stop();
        throw;
    }
    stop();
    return ok;
}

bool parse(const char *text, guint64 min, guint64 max, unsigned *value)
{
    guint64 parsed;
    if (!g_ascii_string_to_unsigned(text, 10, min, max, &parsed, nullptr))
        return false;
    *value = static_cast<unsigned>(parsed);
    return true;
}

} // namespace

int main(int argc, char **argv)
{
    const bool modes = argc == 2 && std::strcmp(argv[1], "modes") == 0;
    unsigned guid, width, height, fps;
    if (!modes && (argc != 7 || std::strcmp(argv[1], "capture") != 0 || !parse(argv[2], 0, UINT32_MAX, &guid) ||
                   !parse(argv[3], 2, 4096, &width) || !parse(argv[4], 2, 2160, &height) ||
                   !parse(argv[5], 1, 120, &fps) || (width | height) % 2 ||
                   (std::strcmp(argv[6], "h264") != 0 && std::strcmp(argv[6], "h265") != 0 &&
                    std::strcmp(argv[6], "x264") != 0))) {
        fail("usage: zed-x-argus modes | capture GUID WIDTH HEIGHT FPS h264|h265|x264");
        return EXIT_FAILURE;
    }
    install_signal_handlers();
    // GStreamer and its plugin scanner must not write into the media stream.
    const int output = modes ? STDOUT_FILENO : fcntl(STDOUT_FILENO, F_DUPFD_CLOEXEC, 3);
    if (output < 0 || (!modes && dup2(STDERR_FILENO, STDOUT_FILENO) < 0)) {
        fail("could not isolate the media output");
        return EXIT_FAILURE;
    }
    try {
        UniqueObj<CameraProvider> argus(CameraProvider::create());
        auto *provider = interface_cast<ICameraProvider>(argus);
        require(provider, "connect to the Argus camera daemon");
        if (modes)
            return list_modes(provider);

        g_autoptr(GError) error = nullptr;
        require(gst_init_check(nullptr, nullptr, &error), "initialize GStreamer");
        g_autoptr(GstElement) pipeline = encoder_pipeline(argv[6], width, height, fps, output);
        EGLDisplay display = eglGetDisplay(EGL_DEFAULT_DISPLAY);
        require(display != EGL_NO_DISPLAY, "open the EGL display");
        bool ok = false;
        try {
            require(gst_element_set_state(pipeline, GST_STATE_PLAYING) != GST_STATE_CHANGE_FAILURE,
                    "start the encoder");
            ok = capture(provider, pipeline, guid, width, height, fps, display);
        } catch (const std::exception &failure) {
            std::fprintf(stderr, "%s\n", failure.what());
        }
        gst_element_set_state(pipeline, GST_STATE_NULL);
        eglTerminate(display);
        return ok || stopped ? EXIT_SUCCESS : EXIT_FAILURE;
    } catch (const std::exception &failure) {
        fail(failure.what());
        return EXIT_FAILURE;
    }
}
