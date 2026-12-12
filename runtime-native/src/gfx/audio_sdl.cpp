// SPDX-License-Identifier: GPL-3.0-or-later
// Native Linux SDL3 AudioSink (PipeWire / PulseAudio / ALSA) for audout & audren.
#ifndef _WIN32
#include <SDL3/SDL.h>

#include <algorithm>
#include <atomic>
#include <cstdint>
#include <cstdlib>
#include <memory>
#include <mutex>
#include <string>
#include <vector>

#include "nxrt/audio_sink.h"
#include "nxrt/config.h"
#include "nxrt/log.h"

namespace nxrt::audio {

using LinuxSinkFactory = std::shared_ptr<AudioSink> (*)();
void register_linux_audio_sink(LinuxSinkFactory fn);

namespace {

constexpr const char* kTag = "audio.sdl";

// Initialises SDL's audio subsystem on first use. platform.cpp initialises video/events/input only,
// because the sink may be asked for before or after the window. SDL documents SDL_InitSubSystem as a
// main-thread call; the boot's F1 page and the first sink open both run there, and the mutex keeps a
// concurrent first call from initialising twice.
std::mutex g_sdl_audio_mu;
bool ensure_sdl_audio_init() {
    std::lock_guard<std::mutex> lk(g_sdl_audio_mu);
    if (SDL_WasInit(SDL_INIT_AUDIO)) return true;
    SDL_SetHint(SDL_HINT_NO_SIGNAL_HANDLERS, "1");
    if (!SDL_InitSubSystem(SDL_INIT_AUDIO)) {
        NXLOG_W(kTag, "SDL_InitSubSystem(AUDIO) failed: %s", SDL_GetError());
        return false;
    }
    const char* driver = SDL_GetCurrentAudioDriver();
    NXLOG_I(kTag, "SDL audio subsystem up: driver %s (%d available; PipeWire/PulseAudio/ALSA are chosen by SDL)",
            driver ? driver : "?", SDL_GetNumAudioDrivers());
    return true;
}

std::string ascii_lower(std::string s) {
    for (char& c : s)
        if (c >= 'A' && c <= 'Z') c = static_cast<char>(c - 'A' + 'a');
    return s;
}

// Resolves [audio] device to an SDL playback device: "default"/empty is SDL's own default (the
// system's current default output, whatever backend serves it); otherwise an exact name, a
// case-insensitive substring, or the numeric SDL device id. The F1 Audio page and the launcher
// store the friendly name, so the name paths are the ones used in practice.
SDL_AudioDeviceID resolve_output_device(const std::string& want, std::string* picked) {
    *picked = "system default";
    if (want.empty() || want == "default") return SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK;
    int count = 0;
    SDL_AudioDeviceID* ids = SDL_GetAudioPlaybackDevices(&count);
    if (!ids) {
        NXLOG_W(kTag, "SDL_GetAudioPlaybackDevices failed while resolving \"%s\": %s", want.c_str(), SDL_GetError());
        return SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK;
    }
    const std::string needle = ascii_lower(want);
    SDL_AudioDeviceID chosen = SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK;
    bool found = false;
    auto consider = [&](SDL_AudioDeviceID id, bool substring) {
        const char* name = SDL_GetAudioDeviceName(id);
        if (!name || !*name) return false;
        const std::string n = name;
        const bool hit = substring ? ascii_lower(n).find(needle) != std::string::npos
                                   : (n == want || ascii_lower(n) == needle || std::to_string(id) == want);
        if (!hit) return false;
        chosen = id;
        *picked = n;
        return true;
    };
    for (int i = 0; i < count && !found; ++i) found = consider(ids[i], false);
    for (int i = 0; i < count && !found; ++i) found = consider(ids[i], true);
    SDL_free(ids);
    if (!found)
        NXLOG_W(kTag, "[audio] device \"%s\" is not an SDL playback device: using the system default", want.c_str());
    return chosen;
}

// The F1 Audio page and list_output_devices() see the same physical playback devices SDL opens.
std::vector<OutputDevice> list_sdl_output_devices() {
    std::vector<OutputDevice> out;
    if (!ensure_sdl_audio_init()) return out;
    int count = 0;
    SDL_AudioDeviceID* ids = SDL_GetAudioPlaybackDevices(&count);
    if (!ids) {
        NXLOG_W(kTag, "SDL_GetAudioPlaybackDevices failed: %s", SDL_GetError());
        return out;
    }
    const char* default_name = SDL_GetAudioDeviceName(SDL_AUDIO_DEVICE_DEFAULT_PLAYBACK);
    bool marked_default = false;
    for (int i = 0; i < count; ++i) {
        const char* name = SDL_GetAudioDeviceName(ids[i]);
        if (!name || !*name) continue;
        OutputDevice d;
        d.name = name;
        d.id = std::to_wstring(ids[i]);   // Linux: the numeric id; F1 and the ini carry the name
        if (!marked_default && default_name && d.name == default_name) {
            d.is_default = true;
            marked_default = true;
        }
        out.push_back(std::move(d));
    }
    SDL_free(ids);
    return out;
}

class SdlAudioSink final : public AudioSink {
public:
    ~SdlAudioSink() override { close(); }

    bool open(uint32_t sample_rate, uint32_t channels) override {
        std::lock_guard<std::mutex> lk(mu_);
        close_locked();
        if (!sample_rate || !channels) return false;
        if (!ensure_sdl_audio_init()) return false;
        SDL_AudioSpec spec{};
        spec.format = SDL_AUDIO_S16;
        spec.channels = static_cast<int>(channels);
        spec.freq = static_cast<int>(sample_rate);
        std::string device_name;
        const std::string want = config_get_str("audio", "device", "default");
        const SDL_AudioDeviceID device = resolve_output_device(want, &device_name);
        stream_ = SDL_OpenAudioDeviceStream(device, &spec, nullptr, nullptr);
        if (!stream_) {
            NXLOG_W(kTag, "SDL_OpenAudioDeviceStream(\"%s\", %u Hz, %u ch) failed: %s", device_name.c_str(), sample_rate, channels,
                    SDL_GetError());
            return false;
        }
        rate_ = sample_rate;
        channels_ = channels;
        started_ = false;
        SDL_SetAudioStreamGain(stream_, effective_volume());
        SDL_ResumeAudioStreamDevice(stream_);
        const char* driver = SDL_GetCurrentAudioDriver();
        NXLOG_I(kTag, "SDL3 audio open: driver %s, device \"%s\", %u Hz, %u ch", driver ? driver : "?", device_name.c_str(), sample_rate,
                channels);
        return true;
    }

    void close() override {
        std::lock_guard<std::mutex> lk(mu_);
        close_locked();
    }

    uint32_t write(const int16_t* pcm, uint32_t frames) override {
        if (!pcm || !frames) return 0;
        std::lock_guard<std::mutex> lk(mu_);
        if (!stream_ || !channels_) return 0;
        frames_written_.fetch_add(frames, std::memory_order_relaxed);
        SDL_SetAudioStreamGain(stream_, effective_volume());
        const uint32_t q_before = queued_frames_locked();
        if (started_ && q_before == 0) underruns_.fetch_add(1, std::memory_order_relaxed);
        // Cap host queue at ~250 ms so latency never runs away if guest submits bursts.
        const uint32_t max_q = std::max<uint32_t>(rate_ / 4, 4096u);
        if (q_before >= max_q) {
            frames_dropped_.fetch_add(frames, std::memory_order_relaxed);
            return 0;
        }
        const uint32_t take = std::min(frames, max_q - q_before);
        const int bytes = static_cast<int>(take * channels_ * sizeof(int16_t));
        if (!SDL_PutAudioStreamData(stream_, pcm, bytes)) {
            frames_dropped_.fetch_add(frames, std::memory_order_relaxed);
            return 0;
        }
        started_ = true;
        frames_accepted_.fetch_add(take, std::memory_order_relaxed);
        if (take < frames) frames_dropped_.fetch_add(frames - take, std::memory_order_relaxed);
        const uint32_t q_after = q_before + take;
        update_bounds(q_after);
        return take;
    }

    uint32_t queued_frames() override {
        std::lock_guard<std::mutex> lk(mu_);
        return queued_frames_locked();
    }

    bool has_device_clock() const override { return true; }
    const char* name() const override { return "sdl3"; }

    SinkStats stats() override {
        SinkStats s;
        s.frames_written = frames_written_.load(std::memory_order_relaxed);
        s.frames_accepted = frames_accepted_.load(std::memory_order_relaxed);
        s.frames_dropped = frames_dropped_.load(std::memory_order_relaxed);
        s.underruns = underruns_.load(std::memory_order_relaxed);
        s.queued_peak_frames = queue_peak_.load(std::memory_order_relaxed);
        const uint32_t low = queue_low_.load(std::memory_order_relaxed);
        s.queued_low_frames = low == 0xffffffffu ? 0 : low;
        s.sample_rate = rate_;
        return s;
    }

private:
    void close_locked() {
        if (stream_) {
            SDL_DestroyAudioStream(stream_);
            stream_ = nullptr;
        }
        started_ = false;
    }

    uint32_t queued_frames_locked() const {
        if (!stream_ || !channels_) return 0;
        const int bytes = SDL_GetAudioStreamQueued(stream_);
        if (bytes <= 0) return 0;
        return static_cast<uint32_t>(bytes) / (channels_ * sizeof(int16_t));
    }

    void update_bounds(uint32_t q) {
        uint32_t p = queue_peak_.load(std::memory_order_relaxed);
        while (q > p && !queue_peak_.compare_exchange_weak(p, q, std::memory_order_relaxed)) {}
        uint32_t l = queue_low_.load(std::memory_order_relaxed);
        while (q < l && !queue_low_.compare_exchange_weak(l, q, std::memory_order_relaxed)) {}
    }

    std::mutex mu_;
    SDL_AudioStream* stream_ = nullptr;
    uint32_t rate_ = 0;
    uint32_t channels_ = 0;
    bool started_ = false;
    std::atomic<uint64_t> frames_written_{0};
    std::atomic<uint64_t> frames_accepted_{0};
    std::atomic<uint64_t> frames_dropped_{0};
    std::atomic<uint64_t> underruns_{0};
    std::atomic<uint32_t> queue_peak_{0};
    std::atomic<uint32_t> queue_low_{0xffffffffu};
};

std::shared_ptr<AudioSink> make_sdl_audio_sink() {
    return std::make_shared<SdlAudioSink>();
}

}  // namespace

void ensure_sdl_audio_sink_registered() {
    register_linux_audio_sink(&make_sdl_audio_sink);
    register_linux_audio_device_enumerator(&list_sdl_output_devices);
}

// The Linux sink accessor: install the factory/enumerator, then select. It is defined here (not in
// src/services/audio_sink.cpp) so a native boot's existing call to nxrt::audio::sink() is an
// undefined reference before the runtime archives are scanned and pulls this member from
// libnxrt_gfx.a; that is how the archive order in build_native_boot.sh resolves it.
std::shared_ptr<AudioSink> sink_impl();

std::shared_ptr<AudioSink> sink() {
    ensure_sdl_audio_sink_registered();
    return sink_impl();
}

}  // namespace nxrt::audio
#endif
