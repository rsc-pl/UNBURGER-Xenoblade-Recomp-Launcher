// SPDX-License-Identifier: GPL-3.0-or-later
// Host audio output for the audio services (S3c). The audio services (audren / audout) produce interleaved 16-bit PCM and
// hand it to the active AudioSink; the sink is pulled by the host device clock. The default sink discards samples (silence), which
// is also what runs under tests. src/services/audio_xaudio2.cpp provides the XAudio2 sink (selected with [audio] sink = xaudio2);
// on Linux the sink is SDL3 (PipeWire / PulseAudio / ALSA, src/gfx/audio_sdl.cpp), selected automatically.
// Options (all under [audio], see docs/INI_REFERENCE.md): wav_dump (tee every frame into a WAV file), volume (process-wide master volume)
// and device (which output endpoint the sink plays on; on Linux an SDL3 playback device name).
#pragma once
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <memory>
#include <string>
#include <vector>

// Linux host sink availability: src/gfx/audio_sdl.cpp is part of the build with the graphics shell
// (NXRT_WITH_GFX) or, without it, when SDL3 is found. That file owns the SDL3 sink, the playback-device
// enumerator and the sink() accessor (so its native link pulls the factory in); without it the plain
// accessor in src/services/audio_sink.cpp is used. The accessor must install the factory itself;
// the shell's play start is not the only way a native boot reaches audio.
#if !defined(_WIN32) && (defined(NXRT_WITH_GFX) || __has_include(<SDL3/SDL.h>))
#define NXRT_AUDIO_SDL_SINK 1
#endif

namespace nxrt::audio {

// Counters a sink keeps over its life. open() does not reset them. A sink with nothing to report leaves a field at zero.
struct SinkStats {
    uint64_t frames_written = 0;    // frames passed to write()
    uint64_t frames_accepted = 0;   // frames the sink queued for playback
    uint64_t frames_dropped = 0;    // frames write() could not queue (device queue full)
    uint64_t underruns = 0;         // times the device ran out of queued audio after playback had started
    uint32_t queued_peak = 0;       // most buffers the device held queued at one time
    uint32_t queued_peak_frames = 0;   // most frames queued at one time (sinks that can measure it)
    uint32_t queued_low_frames = 0;    // fewest frames queued after playback had started (the margin against an underrun)
    uint32_t sample_rate = 0;          // the rate of the last open() (0: never opened); turns frame counts into milliseconds
};

class AudioSink {
public:
    virtual ~AudioSink() = default;
    // Opens the device for `channels` (2 or 6) interleaved int16 channels at `sample_rate` Hz. False on failure.
    virtual bool open(uint32_t sample_rate, uint32_t channels) = 0;
    virtual void close() = 0;
    // Queues `frames` frames (frames * channels int16 values). Returns the number of frames accepted (the rest is dropped when the
    // device queue is full). Never blocks for long.
    virtual uint32_t write(const int16_t* pcm, uint32_t frames) = 0;
    // Frames queued but not yet played.
    virtual uint32_t queued_frames() = 0;
    // True when queued_frames() follows a real (or simulated) device clock that drains at the sample rate. The audio renderer then
    // paces itself by the queue level (it keeps about 40 ms queued) instead of by the host clock, so a device that runs a little fast
    // or slow never overflows or starves the queue. The null sink simulates the drain (see NullSink) but does not advertise a clock;
    // the paced sink does.
    virtual bool has_device_clock() const { return false; }
    virtual const char* name() const = 0;
    // The counters above. The base class has no write path of its own, so by default it reports zeros.
    virtual SinkStats stats() { return {}; }
};

// The null sink: accepts everything, plays nothing, and simulates playback against the steady clock. queued_frames() reports the
// frames written during this open() that the simulated device has not played yet, so a guest audio thread that waits for room
// does not see endless space and spin (the fork measured write_stream at 24% of process CPU when this returned 0). total_frames
// stays a lifetime counter for the stats and for tests; the queue is measured from the frames present at open(), because the
// sink can be reopened at another rate without being destroyed. It does not advertise a device clock: audout paces by the host
// clock, and the paced sink is the explicit simulated-device implementation.
class NullSink : public AudioSink {
public:
    bool open(uint32_t sr, uint32_t ch) override {
        rate = sr;
        channels = ch;
        started = std::chrono::steady_clock::now();
        open_base = total_frames;
        return true;
    }
    void close() override;   // logs the stats line (src/services/audio_sink.cpp)
    uint32_t write(const int16_t*, uint32_t frames) override { total_frames += frames; return frames; }
    uint32_t queued_frames() override {
        if (!rate) return 0;
        const uint64_t written = total_frames - open_base;
        const double played = std::chrono::duration<double>(std::chrono::steady_clock::now() - started).count() * rate;
        return played >= static_cast<double>(written) ? 0u : static_cast<uint32_t>(static_cast<double>(written) - played);
    }
    const char* name() const override { return "null"; }
    SinkStats stats() override {
        SinkStats s;
        s.frames_written = total_frames;
        s.frames_accepted = total_frames;
        s.sample_rate = rate;
        return s;
    }
    uint32_t rate = 0, channels = 0;
    uint64_t total_frames = 0;
    uint64_t open_base = 0;                                     // total_frames when open() last ran (per-open queue origin)
    std::chrono::steady_clock::time_point started{};            // when the simulated device started draining this opening
};

void set_sink(std::shared_ptr<AudioSink> s);          // replaces the active sink (closing the old one)
// Never null. [audio] sink: auto (default: XAudio2 when it can open the default output device, else the null sink), xaudio2 (the same,
// but a failure is a warning), paced (a simulated device), null (discard). With [audio] wav_dump set, the chosen sink is wrapped in
// a WAV tee (make_wav_tee).
// On Linux with the SDL3 sink compiled in (NXRT_AUDIO_SDL_SINK), src/gfx/audio_sdl.cpp defines this
// accessor: it installs the sink factory before selecting, so the first audio call cannot fall back to
// the null sink merely because play-start registration is missing or has not run yet.
#ifdef NXRT_AUDIO_SDL_SINK
void ensure_sdl_audio_sink_registered();              // src/gfx/audio_sdl.cpp; idempotent
#endif
std::shared_ptr<AudioSink> sink();
std::shared_ptr<AudioSink> make_xaudio2_sink();       // src/services/audio_xaudio2.cpp; nullptr when XAudio2 is unavailable
// A simulated device: consumes queued frames at the sample rate (times 1 + skew_ppm / 1e6) on the host clock, counts the times it
// ran dry and the lowest and highest queue level. No output. [audio] sink = paced ([audio] paced_ppm sets the skew); what the tests and
// the underrun checks run on when no audio device is present. src/services/audio_paced.cpp.
std::shared_ptr<AudioSink> make_paced_sink(double skew_ppm = 0.0);

// A sink that forwards everything to `inner` and also writes every frame passed to write() into a 16-bit PCM WAV file at `path`.
// The file is opened at the rate and channel count of each open(); a later open() with different parameters starts a new file
// named <stem>.1<ext>, <stem>.2<ext>, and so on. The WAV header is patched about once per second of audio and at close().
// src/services/audio_wav.cpp.
std::shared_ptr<AudioSink> make_wav_tee(std::shared_ptr<AudioSink> inner, const std::string& path);

// Writes 16-bit PCM WAV files. Stereo is WAVE_FORMAT_PCM; 6 channels is WAVE_FORMAT_EXTENSIBLE with channel mask 0x3F.
// The header sizes are kept valid while the file is open, so a process that dies without close() still leaves a readable file.
class WavWriter {
public:
    WavWriter() = default;
    ~WavWriter();
    WavWriter(const WavWriter&) = delete;
    WavWriter& operator=(const WavWriter&) = delete;

    // Creates (truncates) the file and writes the header. Closes any file already open. False on failure.
    bool open(const std::string& path, uint32_t sample_rate, uint32_t channels);
    // Appends `frames` frames (frames * channels int16 values). No-op when the file is not open.
    void write(const int16_t* pcm, uint32_t frames);
    // Patches the header and closes the file. Safe to call when nothing is open.
    void close();

    bool is_open() const { return file_ != nullptr; }
    uint32_t sample_rate() const { return sample_rate_; }
    uint32_t channels() const { return channels_; }
    uint64_t frames_written() const { return frames_; }

private:
    void patch_header();

    std::FILE* file_ = nullptr;
    uint32_t sample_rate_ = 0;
    uint32_t channels_ = 0;
    uint64_t frames_ = 0;
    uint64_t data_bytes_ = 0;          // sample bytes written so far
    uint64_t bytes_at_patch_ = 0;      // data_bytes_ when the header was last patched
    uint64_t bytes_per_second_ = 0;
    size_t header_size_ = 0;           // 44 for stereo, 68 for extensible
};

// Master volume, process wide: [audio] volume (0.0 to 1.0, default 1.0), clamped. XAudio2Sink applies it to its source voice.
void set_master_volume(float volume);   // clamped to [0, 1]; NaN is ignored
float master_volume();
// Mute switch on top of the master volume (play mode sets it while the window has no focus and the player asked for that). Not part of
// master_volume(): the volume the player chose is kept. effective_volume() is what a sink applies: 0 while muted, else master_volume().
void set_muted(bool muted);
bool muted();
float effective_volume();

// Periodic stats: while a sink is active, a low-priority thread samples its queue every 10 ms and every [audio] stats_interval seconds
// (default 10, 0 = off) logs one line: queue depth (average, min..max in ms = the output latency), underruns, drops and the rate the
// guest delivered frames at over the interval (should be the sample rate; less means the audio is starved or stretched).
// Started by sink() when it picks the sink; stopped at exit.
void start_periodic_stats();

// One line with the counters of the active sink, e.g. "sink xaudio2: written 4800, accepted 4800, ...".
std::string stats_report();
// The same line for one sink, given its name and counters. Each sink's close() logs this.
std::string format_stats(const char* sink_name, const SinkStats& s);

// An active render endpoint. `id` is the endpoint id (what [audio] device accepts as an exact value); `name` is the friendly name.
struct OutputDevice {
    std::wstring id;
    std::string name;   // UTF-8
    bool is_default = false;
};
#ifndef _WIN32
// Linux enumeration is owned by the SDL3 sink (src/gfx/audio_sdl.cpp); src/services/audio_devices.cpp
// is compiled into nxrt without SDL headers, so it asks for the list through this hook. It is
// installed together with the sink factory by ensure_sdl_audio_sink_registered().
using LinuxDeviceEnumerator = std::vector<OutputDevice> (*)();
void register_linux_audio_device_enumerator(LinuxDeviceEnumerator fn);
#endif
// The active render endpoints, in the system's order. Empty when there are none or enumeration fails. src/services/audio_devices.cpp.
std::vector<OutputDevice> list_output_devices();

}  // namespace nxrt::audio
