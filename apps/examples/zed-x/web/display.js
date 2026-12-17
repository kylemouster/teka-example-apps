(function () {
    'use strict';

    var root = element('root');
    if (!root) return;
    var app = tekaAppApi('teka-zed-x');
    var cameraList = element('cameras');
    var source = element('source');
    var toggleButton = element('toggle');
    var applyButton = element('apply');
    var stopButton = element('stop');
    var recordButton = element('record');
    var durationInput = element('duration');
    var groups = element('groups');
    var modes = {
        HD1200_60: '1920×1200 · 60 fps',
        HD1200_30: '1920×1200 · 30 fps',
        HD1200_15: '1920×1200 · 15 fps',
        SVGA_120: '960×600 · 120 fps',
        SVGA_30: '960×600 · 30 fps',
    };
    var modeNotes = {
        HD1200_60: 'Full resolution at 60 fps.',
        HD1200_30: 'Full resolution at 30 fps, half the bitrate.',
        HD1200_15: 'Full resolution at 15 fps, for more software-encoded feeds.',
        SVGA_120: 'Binned to 960×600 for 120 fps. H.264 only.',
        SVGA_30: 'Binned to 960×600 at 30 fps, the lightest software encode.',
    };
    // The Mini's shared frame sync drives these modes, so every camera using one runs the same rate.
    var synced = ['HD1200_60', 'HD1200_30', 'HD1200_15'];
    var codecs = { H264: 'H.264', H265: 'H.265' };
    var feedStates = { STARTING: 'Starting', LIVE: 'Live', LOST: 'Lost' };
    var state = null;
    var draft = null;
    var busy = false;
    var requestError = '';
    var connectionError = 'Connecting to the camera service…';
    var rtc = null;
    var retry = null;
    var retryKey = '';
    var mediaError = '';
    // Set once direct WebRTC fails to connect; this page then streams over the WebSocket.
    var udpBlocked = false;
    var running = false;
    var rendered = { groups: new Map(), feeds: new Map() };

    function element(name) {
        return document.getElementById('zed-' + name);
    }

    function setText(target, value) {
        value = value || '';
        if (target.textContent !== value) target.textContent = value;
    }

    function clone(name) {
        // Safari can decode but not draw videos created in a template's windowless document.
        return document.importNode(element(name).content.firstElementChild, true);
    }

    function sum(values) {
        values = values.filter(value => value != null);
        return values.length ? values.reduce((total, value) => total + value, 0) : null;
    }

    // Delivered to this browser over captured on the appliance, to tell network loss from capture loss.
    function pair(delivered, captured, unit) {
        return captured == null ? '' : (delivered == null ? '–' : delivered.toFixed(1)) + '/' + captured.toFixed(1) + ' ' + unit;
    }

    function megabits(feeds) {
        var bits = key => sum(feeds.map(key));
        var mega = bits => bits == null ? null : bits / 1e6;
        return pair(mega(bits(feed => rtc?.delivered?.get(feed.id)?.bits)), mega(bits(feed => feed.bitrate)), 'Mb/s');
    }

    // Variants are the shared Mission Control badge colors.
    // Chips update in place so a tooltip stays open while rates change.
    function setChips(target, chips) {
        while (target.children.length > chips.length) target.lastElementChild.remove();
        chips.forEach(function ([text, variant, hint], index) {
            var chip = target.children[index] || target.appendChild(document.createElement('span'));
            var name = 'app-meta-chip app-meta-chip--' + variant;
            if (chip.className !== name) chip.className = name;
            setText(chip, text);
            if (chip.title !== (hint || '')) chip.title = hint || '';
        });
    }

    function setCollapsed(collapsed) {
        source.classList.toggle('hz-collapsed', collapsed);
        toggleButton.setAttribute('aria-expanded', String(!collapsed));
        setText(toggleButton, collapsed ? 'Configure' : 'Hide');
    }

    function receivable() {
        return window.RTCRtpReceiver?.getCapabilities?.('video')?.codecs || [];
    }

    // The appliance sends H.264 High (packetization-mode 1) or H.265. Decoders for the
    // High 10, 4:2:2 and 4:4:4 profiles also decode High.
    function preferences(codec) {
        return receivable().filter(function (entry) {
            var fmtp = entry.sdpFmtpLine || '';
            if (codec === 'H265') return entry.mimeType.toLowerCase() === 'video/h265';
            return entry.mimeType.toLowerCase() === 'video/h264' && /(?:^|;)packetization-mode=1(?:;|$)/.test(fmtp) &&
                /(?:^|;)profile-level-id=(?:64|6e|7a|f4)/i.test(fmtp);
        });
    }

    // Per camera: its capture mode and the sensors to stream. Cameras absent from the selection start off.
    function settings(camera) {
        var entry = draft.get(camera.id);
        if (!entry) draft.set(camera.id, entry = { mode: camera.modes[0] || null, feeds: [] });
        if (!camera.modes.includes(entry.mode)) entry.mode = camera.modes[0] || null;
        return entry;
    }

    // Other enabled cameras whose rate the shared frame sync ties to this one.
    function linked(camera) {
        var entry = settings(camera);
        if (!synced.includes(entry.mode)) return [];
        return (state?.cameras || []).filter(function (other) {
            var settled = settings(other);
            return other.id !== camera.id && settled.feeds.length && synced.includes(settled.mode);
        });
    }

    function request() {
        return (state?.cameras || []).filter(camera => camera.feeds.every(feed => feed.detected)).flatMap(function (camera) {
            var entry = settings(camera);
            var feeds = camera.feeds.map(feed => feed.name).filter(name => entry.feeds.includes(name));
            return feeds.length && entry.mode ? [{ id: camera.id, mode: entry.mode, feeds }] : [];
        });
    }

    function renderCameras() {
        var cameras = state?.cameras || [];
        var key = JSON.stringify([state?.discovery_error, cameras.map(camera => [camera.id, camera.feeds.map(feed => feed.name), camera.modes])]);
        if (cameraList.dataset.key !== key) {
            cameraList.dataset.key = key;
            cameraList.replaceChildren(...cameras.map(function (camera) {
                var block = clone('camera-template');
                var entry = settings(camera);
                block.querySelector('.hz-switches').replaceChildren(...camera.feeds.map(function (feed) {
                    var option = clone('sensor-template');
                    var input = option.querySelector('input');
                    input.value = feed.name;
                    input.addEventListener('change', function () {
                        var enabling = !entry.feeds.length;
                        entry.feeds = entry.feeds.filter(name => name !== feed.name);
                        if (input.checked) entry.feeds.push(feed.name);
                        // A camera joining the session adopts the frame-synced rate already chosen.
                        var other = enabling && linked(camera)[0];
                        if (other) entry.mode = settings(other).mode;
                        render();
                    });
                    setText(option.querySelectorAll('span')[1], formatChipLabel(feed.name));
                    return option;
                }));
                var select = block.querySelector('select');
                select.replaceChildren(...camera.modes.map(mode => new Option(modes[mode] || mode, mode)));
                select.addEventListener('change', function () {
                    entry.mode = select.value;
                    if (entry.feeds.length) linked(camera).forEach(other => settings(other).mode = entry.mode);
                    render();
                });
                return block;
            }));
            if (!cameras.length) setText(cameraList, state?.discovery_error || 'No cameras detected.');
        }
        cameraList.querySelectorAll('.hz-camera').forEach(function (block, index) {
            var camera = cameras[index];
            var entry = settings(camera);
            var detected = camera.feeds.every(feed => feed.detected);
            setText(block.querySelector('.hz-camera-name'), camera.label);
            setChips(block.querySelector('.iface-block-chips'), detected ?
                [[camera.sensor + (camera.feeds.length > 1 ? ' stereo' : ' mono'), 'type']] : [['Not detected', 'ro']]);
            block.querySelectorAll('.mc-switch').forEach(function (option) {
                var input = option.querySelector('input');
                input.checked = entry.feeds.includes(input.value);
                input.disabled = busy || !detected;
                option.classList.toggle('hz-disabled', input.disabled);
            });
            var select = block.querySelector('select');
            select.value = entry.mode || '';
            select.disabled = busy || !detected || !camera.modes.length;
            var note = !camera.modes.length ? 'Argus offers no supported mode for this camera.' :
                !entry.feeds.length ? 'Off. Enable a sensor to stream this camera.' : modeNotes[entry.mode];
            if (entry.feeds.length && linked(camera).length) note += ' Linked to the other full-resolution camera.';
            setText(block.querySelector('.hz-note'), note);
        });
    }

    function renderRecording() {
        var recording = state?.recording;
        var clip = recording?.download_url ? recording.clip : null;
        element('recording').hidden = !state?.session && !clip;
        var active = ['RECORDING', 'FINALIZING'].includes(recording?.status);
        recordButton.disabled = busy || active || state?.state !== 'STREAMING';
        durationInput.disabled = recordButton.disabled;
        recordButton.hidden = durationInput.parentElement.hidden = !state?.session;
        var chips = [];
        if (recording?.status === 'RECORDING') chips.push(['Recording ' + recording.elapsed + ' of ' + recording.duration + ' s', 'state']);
        else if (recording?.status === 'FINALIZING') chips.push(['Saving…', 'state']);
        else if (recording?.status === 'ERROR') chips.push([recording.error, 'ro']);
        if (clip) {
            var started = new Date(clip.started_at_unix * 1000).toISOString().replace('T', ' ').replace(/\.\d+Z$/, ' UTC');
            chips.push(['Latest: ' + started + ' · ' + clip.duration + ' s · ' + codecs[clip.codec] + ' · ' +
                clip.tracks + (clip.tracks === 1 ? ' track' : ' tracks'), 'type']);
        }
        setChips(element('record-status'), chips);
        var download = element('download');
        download.hidden = !clip;
        if (clip) download.href = app.api('/' + recording.download_url);
    }

    function fullscreen(button, target) {
        button.addEventListener('click', function () {
            if (document.fullscreenElement === target) document.exitFullscreen();
            else target.requestFullscreen?.();
        });
    }

    // Moving an element exits fullscreen, so move it only when its position changes.
    function place(parent, child, index) {
        if (parent.children[index] !== child) parent.insertBefore(child, parent.children[index] || null);
    }

    function renderFeeds() {
        var session = state?.session;
        var feeds = session?.feeds || [];
        element('live').hidden = element('fullscreen').hidden = !feeds.length;
        var cameras = [...new Set(feeds.map(feed => feed.camera))];
        for (var [id, group] of rendered.groups) {
            if (!cameras.includes(id)) {
                group.remove();
                rendered.groups.delete(id);
            }
        }
        for (var [id, figure] of rendered.feeds) {
            if (!feeds.some(feed => feed.id === id)) {
                figure.remove();
                rendered.feeds.delete(id);
            }
        }
        cameras.forEach(function (id, index) {
            var group = rendered.groups.get(id);
            if (!group) {
                group = clone('group-template');
                fullscreen(group.querySelector('button'), group);
                rendered.groups.set(id, group);
            }
            place(groups, group, index);
            var label = state.cameras.find(camera => camera.id === id)?.label || id;
            var owned = feeds.filter(feed => feed.camera === id);
            setText(group.querySelector('.hz-title'), label);
            var [mode, bitrate] = group.querySelectorAll('.hz-hud-chip');
            setText(mode, modes[owned[0].mode]);
            setText(bitrate, megabits(owned));
            group.querySelector('button').setAttribute('aria-label', label + ' fullscreen');
            var list = group.querySelector('.hz-feeds');
            owned.forEach(function (feed, index) {
                var figure = rendered.feeds.get(feed.id);
                if (!figure) {
                    rendered.feeds.set(feed.id, figure = clone('feed-template'));
                    fullscreen(figure.querySelector('button'), figure);
                }
                place(list, figure, index);
                var video = figure.querySelector('video');
                // Safari lacks captureStream(), so fallback players replace the tiles' videos.
                var player = rtc?.videos?.get(feed.id);
                if (player && video !== player) video.replaceWith(video = player);
                var stream = rtc?.streams?.get(feed.id) || null;
                if (video.srcObject !== stream) video.srcObject = stream;
                var name = formatChipLabel(feed.name);
                var chips = figure.querySelectorAll('.hz-hud-chip');
                setText(chips[0], name);
                setText(chips[1], codecs[session.codec]);
                setText(chips[2], feed.width + '×' + feed.height);
                setText(chips[3], feed.state === 'LIVE' && feed.capture_fps != null ?
                    pair(rtc?.delivered?.get(feed.id)?.fps, feed.capture_fps, 'fps') : feedStates[feed.state]);
                setText(chips[4], megabits([feed]));
                figure.querySelector('button').setAttribute('aria-label', label + ' ' + feed.name + ' fullscreen');
            });
        });
    }

    function render() {
        if (state && !draft) draft = new Map(state.selection.cameras.map(entry => [entry.id, { mode: entry.mode, feeds: [...entry.feeds] }]));
        var streaming = Boolean(state?.session);
        var status = connectionError ? ['Offline', 'ro'] : busy ? ['Working…', 'state'] :
            state?.state === 'STREAMING' ? ['Streaming', 'usage'] : state?.state === 'STARTING' ? ['Starting', 'state'] :
            state?.state === 'ERROR' ? ['Camera error', 'ro'] : state ? ['Stopped', 'type'] : ['Connecting', 'state'];
        var chips = streaming ? [status, [codecs[state.session.codec], 'type']] : [status];
        var total = streaming ? megabits(state.session.feeds) : '';
        if (total) chips.push(['Total ' + total, 'type', 'Received by this browser / encoded on the appliance, all feeds']);
        if (streaming && rtc?.socketOnly) chips.push(['Web fallback', 'state', rtc.socketOnly]);
        if (state?.software_encoding) chips.push(['Software', 'state', 'This module has no hardware encoder, so the CPU encodes H.264: ' +
            'up to two 1920×1200 feeds at 30 fps. Use 15 fps or 960×600 for more feeds.']);
        setChips(element('chips'), chips);
        // Collapse only on running/stopped transitions so a manual toggle holds.
        if (state && streaming !== running) {
            running = streaming;
            setCollapsed(running);
        }
        if (draft) renderCameras();
        applyButton.disabled = busy || !draft || !request().length || connectionError !== '';
        stopButton.disabled = busy || !streaming;
        setText(element('error'), connectionError || requestError || state?.error || state?.argus_error);
        setText(element('media-error'), streaming ? mediaError : '');
        renderRecording();
        renderFeeds();
        syncRtc();
    }

    function closeRtc() {
        clearTimeout(retry);
        retry = null;
        if (!rtc) return;
        clearInterval(rtc.sampler);
        rtc.abort.abort();
        rtc.socket?.close();
        rtc.peer?.close();
        rtc.players?.forEach(function (player) {
            player.video.removeAttribute('src');
            player.video.load();
        });
        rtc = null;
    }

    function step(target, event, signal, deadline) {
        return new Promise(function (resolve, reject) {
            var timer = setTimeout(() => done(new Error('The camera did not answer in time.')), deadline);
            function done(error, value) {
                clearTimeout(timer);
                target.removeEventListener(event, success);
                signal.removeEventListener('abort', aborted);
                error ? reject(error) : resolve(value);
            }
            function success(value) { done(null, value); }
            function aborted() { done(new Error('aborted')); }
            target.addEventListener(event, success);
            signal.addEventListener('abort', aborted);
            if (signal.aborted) aborted();
        });
    }

    async function connect(session, offered) {
        var signal = session.abort.signal;
        var peer = session.peer;
        var tracks = session.ids.map(function () {
            var transceiver = peer.addTransceiver('video', { direction: 'recvonly' });
            transceiver.setCodecPreferences(offered);
            var receiver = transceiver.receiver;
            if ('jitterBufferTarget' in receiver) receiver.jitterBufferTarget = 0;
            return receiver.track;
        });
        var answered = false;
        var connected = false;
        peer.onconnectionstatechange = function () {
            if (peer.connectionState === 'connected') {
                connected = true;
                mediaError = '';
                session.streams = new Map(session.ids.map((id, index) => [id, new MediaStream([tracks[index]])]));
                render();
            } else if (peer.connectionState === 'failed') {
                connected ? session.fail('The video connection failed. Reconnecting…') : session.blocked();
            } else if (peer.connectionState === 'disconnected') {
                session.fail('The video connection was interrupted. Reconnecting…');
            }
        };
        await peer.setLocalDescription();
        while (peer.iceGatheringState !== 'complete') await step(peer, 'icegatheringstatechange', signal, 5000);
        var socket = session.socket = new WebSocket(wsUrl() + app.api('/streams/webrtc'));
        // The sender gives up when ICE fails, which usually closes the socket before the browser reports it.
        socket.addEventListener('close', function () {
            answered && !connected ? session.blocked() : session.fail('The video connection closed. Reconnecting…');
        });
        await step(socket, 'open', signal, 5000);
        socket.send(JSON.stringify({ sdp: peer.localDescription.sdp, feeds: session.ids, token: session.token }));
        var reply = JSON.parse((await step(socket, 'message', signal, 15000)).data);
        if (reply.error) throw new Error(reply.error);
        await peer.setRemoteDescription({ type: 'answer', sdp: reply.sdp });
        answered = true;
        session.received = async function () {
            var bytes = new Map();
            (await peer.getStats()).forEach(function (report) {
                var index = tracks.findIndex(track => track.id === report.trackIdentifier);
                if (report.type === 'inbound-rtp' && index >= 0) bytes.set(session.ids[index], report.bytesReceived);
            });
            return bytes;
        };
        // ICE and DTLS finish within a second on a reachable network.
        setTimeout(() => connected || session.blocked(), 3000);
    }

    function bytes(hex) {
        return new Uint8Array(hex.match(/../g).map(pair => parseInt(pair, 16)));
    }

    // Big-endian fields of the given byte widths; other widths are reserved zeros.
    function fields(...pairs) {
        var out = new Uint8Array(pairs.reduce((size, [, width]) => size + width, 0));
        var view = new DataView(out.buffer);
        pairs.reduce(function (offset, [value, width]) {
            if (width === 8) view.setBigUint64(offset, BigInt(value));
            else if (width === 4) view.setUint32(offset, value);
            else if (width === 2) view.setUint16(offset, value);
            return offset + width;
        }, 0);
        return out;
    }

    // An ISO BMFF box (ISO/IEC 14496-12).
    function box(type, ...parts) {
        var size = parts.reduce((sum, part) => sum + part.length, 8);
        var out = new Uint8Array(size);
        new DataView(out.buffer).setUint32(0, size);
        out.set([...type].map(char => char.charCodeAt(0)), 4);
        parts.reduce((offset, part) => (out.set(part, offset), offset + part.length), 8);
        return out;
    }

    var MATRIX = fields([0x10000, 4], [0, 12], [0x10000, 4], [0, 12], [0x40000000, 4]);
    var TIMESCALE = 1e6;

    // Fragmented MP4 init segment for one track of length-prefixed H.264 (avcC) or H.265 (hvcC).
    function initSegment(codec, description, width, height) {
        var entry = codec.startsWith('avc1') ? ['avc1', 'avcC'] : ['hvc1', 'hvcC'];
        var sample = box(entry[0], fields([0, 6], [1, 2], [0, 16], [width, 2], [height, 2], [0x480000, 4], [0x480000, 4],
            [0, 4], [1, 2], [0, 32], [0x18, 2], [0xffff, 2]), box(entry[1], description));
        var table = type => box(type, fields([0, 8]));
        return new Uint8Array([...box('ftyp', fields([0x69736f6d, 4], [0x200, 4], [0x69736f6d, 4], [0x69736f36, 4])), ...box('moov',
            box('mvhd', fields([0, 12], [TIMESCALE, 4], [0, 4], [0x10000, 4], [0x100, 2], [0, 10]), MATRIX, fields([0, 24], [2, 4])),
            box('trak',
                box('tkhd', fields([3, 4], [0, 8], [1, 4], [0, 16], [0, 8]), MATRIX, fields([width << 16 >>> 0, 4], [height << 16 >>> 0, 4])),
                box('mdia',
                    box('mdhd', fields([0, 12], [TIMESCALE, 4], [0, 4], [0x55c4, 2], [0, 2])),
                    box('hdlr', fields([0, 8], [0x76696465, 4], [0, 13])),
                    box('minf',
                        box('vmhd', fields([1, 4], [0, 8])),
                        box('dinf', box('dref', fields([0, 4], [1, 4]), box('url ', fields([1, 4])))),
                        box('stbl', box('stsd', fields([0, 4], [1, 4]), sample), table('stts'), table('stsc'),
                            box('stsz', fields([0, 12])), table('stco'))))),
            box('mvex', box('trex', fields([0, 4], [1, 4], [1, 4], [0, 12]))))]);
    }

    // One sample as a movie fragment; a keyframe does not depend on others, a delta frame is not a sync sample.
    function fragment(sequence, time, duration, key, data) {
        var moof = offset => box('moof', box('mfhd', fields([0, 4], [sequence, 4])), box('traf',
            box('tfhd', fields([0x20000, 4], [1, 4])),
            box('tfdt', fields([0x1000000, 4], [time, 8])),
            box('trun', fields([0x701, 4], [1, 4], [offset, 4], [duration, 4], [data.length, 4], [key ? 0x2000000 : 0x1010000, 4]))));
        return [moof(moof(0).length + 8), fields([data.length + 8, 4], [0x6d646174, 4]), data];
    }

    // Plays one track through Media Source Extensions, which unlike WebCodecs also work on plain HTTP pages.
    function player(session, track, feed) {
        var type = 'video/mp4; codecs="' + track.codec + '"';
        if (!MediaSource.isTypeSupported(type)) throw new Error('This browser cannot decode the ' + codecs[session.codec] + ' video.');
        var video = document.importNode(element('feed-template').content.querySelector('video'));
        var source = new MediaSource();
        var pending = [];
        var buffer = null;
        var sequence = 0;
        var start = null;
        var last = null;
        var interval = Math.round(TIMESCALE / 30);
        var waiting = false;
        var received = 0;
        video.muted = true;
        video.src = URL.createObjectURL(source);
        video.addEventListener('error', () => session.fail('This browser cannot decode the ' + codecs[session.codec] + ' video.'));
        source.addEventListener('sourceopen', function () {
            URL.revokeObjectURL(video.src);
            buffer = source.addSourceBuffer(type);
            buffer.addEventListener('updateend', function () {
                var ranges = buffer.buffered;
                if (!ranges.length) return flush();
                var end = ranges.end(ranges.length - 1);
                // Chase the live edge, also across a gap left by frames skipped to resync.
                if (end - video.currentTime > 0.5) video.currentTime = end - 0.1;
                if (video.currentTime - ranges.start(0) > 10) buffer.remove(0, video.currentTime - 5);
                else flush();
            });
            buffer.appendBuffer(initSegment(track.codec, bytes(track.description), feed.width, feed.height));
        }, { once: true });
        function flush() {
            if (!buffer || buffer.updating || !pending.length) return;
            var parts = pending.splice(0);
            var data = new Uint8Array(parts.reduce((size, part) => size + part.length, 0));
            parts.reduce((offset, part) => (data.set(part, offset), offset + part.length), 0);
            buffer.appendBuffer(data);
        }
        return {
            video,
            received: () => received,
            push: function (key, time, data) {
                received += data.length;
                // Skip to the next keyframe rather than let playback fall behind live.
                if (pending.length > 90) {
                    pending.length = 0;
                    waiting = true;
                }
                if (waiting && !key) return;
                waiting = false;
                start ??= time;
                if (last != null && time > last) interval = time - last;
                last = time;
                pending.push(...fragment(++sequence, time - start, interval, key, data));
                flush();
            },
        };
    }

    // Fallback: the same encodes over a WebSocket, played through Media Source Extensions.
    async function relay(session) {
        var socket = session.socket = new WebSocket(wsUrl() + app.api('/streams/websocket'));
        socket.binaryType = 'arraybuffer';
        socket.addEventListener('close', () => session.fail('The video connection closed. Reconnecting…'));
        await step(socket, 'open', session.abort.signal, 5000);
        socket.send(JSON.stringify({ feeds: session.ids, token: session.token }));
        var reply = JSON.parse((await step(socket, 'message', session.abort.signal, 15000)).data);
        if (reply.error) throw new Error(reply.error);
        // No awaits from here until the media listener is attached, so no unit is missed.
        var players = session.players = reply.tracks.map((track, index) =>
            player(session, track, state.session.feeds.find(feed => feed.id === session.ids[index])));
        socket.addEventListener('message', function (event) {
            if (typeof event.data === 'string') {
                session.fail(JSON.parse(event.data).error || 'The video connection failed.');
                return;
            }
            var view = new DataView(event.data);
            players[view.getUint8(0)]?.push(view.getUint8(1) === 1, Number(view.getBigUint64(2) / 1000n), new Uint8Array(event.data, 10));
        });
        session.received = async () => new Map(session.ids.map((id, index) => [id, players[index].received()]));
        mediaError = '';
        session.videos = new Map(session.ids.map((id, index) => [id, players[index].video]));
        render();
    }

    // Bytes received and frames presented per feed, over the last interval.
    async function sample(session) {
        var bytes = await session.received?.();
        if (!bytes || rtc !== session) return;
        var frames = new Map(session.ids.map(id => [id, rendered.feeds.get(id)?.querySelector('video').getVideoPlaybackQuality().totalVideoFrames]));
        var now = performance.now();
        var last = session.sampled;
        session.sampled = { now, bytes, frames };
        if (!last) return;
        var seconds = (now - last.now) / 1000;
        var rate = (values, previous, id, scale = 1) => values.get(id) == null || previous.get(id) == null ? null :
            Math.max(0, values.get(id) - previous.get(id)) * scale / seconds;
        session.delivered = new Map(session.ids.map(id => [id, {
            bits: rate(bytes, last.bytes, id, 8),
            fps: rate(frames, last.frames, id),
        }]));
        render();
    }

    function syncRtc() {
        var session = state?.state === 'STREAMING' && !document.hidden ? state.session : null;
        // A lost camera must not take the other feeds down with it.
        var ids = session?.feeds.filter(feed => feed.state === 'LIVE').map(feed => feed.id) || [];
        var offered = window.RTCPeerConnection ? preferences(session?.codec) : [];
        var ports = session?.rtc_ports;
        var socketOnly = udpBlocked ? 'Direct video could not reach the appliance' +
            (ports ? ' on UDP ports ' + ports[0] + '–' + ports[1] : '') +
            ', so it streams over the web connection with more latency. Allow those ports for direct video.' :
            !offered.length ? 'This browser cannot receive ' + codecs[session?.codec] +
            ' over WebRTC, so video streams over the web connection with more latency.' : '';
        var key = ids.length ? [Boolean(socketOnly), session.webrtc_token, session.codec, ...ids].join() : '';
        if (rtc?.key === key || (retry && retryKey === key)) return;
        closeRtc();
        if (!ids.length) return;
        if (socketOnly && !window.MediaSource) {
            mediaError = 'This browser cannot receive ' + codecs[session.codec] + ' video. Use Chromium.';
            return;
        }
        var current = rtc = {
            key, ids, socketOnly, codec: session.codec, token: session.webrtc_token,
            abort: new AbortController(),
            peer: socketOnly ? null : new RTCPeerConnection({ bundlePolicy: 'max-bundle' }),
            blocked: function () {
                if (rtc !== current) return;
                udpBlocked = true;
                closeRtc();
                render();
            },
            fail: function (message) {
                if (rtc !== current) return;
                mediaError = message;
                closeRtc();
                retryKey = key;
                retry = setTimeout(function () { retry = null; render(); }, 3000);
                render();
            },
        };
        current.sampler = setInterval(() => sample(current), 1000);
        (socketOnly ? relay(current) : connect(current, offered)).catch(error => current.fail(error.message));
    }

    async function post(action, body) {
        if (busy) return;
        busy = true;
        requestError = '';
        render();
        var controller = new AbortController();
        var timer = setTimeout(() => controller.abort(), 20000);
        try {
            var response = await fetchApp(app.api('/' + action), {
                signal: controller.signal, method: 'POST',
                headers: { 'Content-Type': 'application/json' }, body: JSON.stringify(body),
            });
            var value = await response.json();
            if (typeof value?.state === 'string') state = value;
            if (!response.ok) {
                requestError = response.status === 401 ? 'Sign in to use the cameras.' :
                    value?.error || 'Camera request failed (' + response.status + ').';
            }
        } catch (error) {
            requestError = error.name === 'AbortError' ? 'The camera request timed out. Try again.' : error.message;
        } finally {
            clearTimeout(timer);
            busy = false;
            render();
        }
    }

    toggleButton.addEventListener('click', () => setCollapsed(!source.classList.contains('hz-collapsed')));
    fullscreen(element('fullscreen'), element('live'));
    applyButton.addEventListener('click', function () {
        mediaError = '';
        post('start', { cameras: request(), h265: preferences('H265').length > 0 });
    });
    stopButton.addEventListener('click', () => post('stop', {}));
    recordButton.addEventListener('click', function () {
        if (durationInput.reportValidity()) post('record', { duration: durationInput.valueAsNumber });
    });
    document.addEventListener('visibilitychange', render);

    appWs(app.appId, '/status/stream', function (message) {
        if (message?.type !== 'SNAPSHOT') return;
        state = message.data;
        connectionError = '';
        if (!busy) render();
    }, {
        shouldReconnect: function () {
            if (!root.isConnected) {
                closeRtc();
                return false;
            }
            connectionError = window.shouldConnectSessionStreams?.() === false ? 'Sign in to use the cameras.' :
                'Camera status connection lost. Reconnecting…';
            render();
            return true;
        },
    });
})();
