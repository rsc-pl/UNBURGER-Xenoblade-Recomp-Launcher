// SPDX-License-Identifier: GPL-3.0-or-later
// Lists the active render endpoints (IMMDeviceEnumerator) for [audio] device and for the start-up log of the XAudio2 sink.
#ifdef _WIN32
#include <windows.h>
#include <objbase.h>
#include <mmdeviceapi.h>
#include <functiondiscoverykeys_devpkey.h>
#endif

#include <atomic>
#include <string>
#include <vector>

#include "nxrt/audio_sink.h"

#ifdef _WIN32
#pragma comment(lib, "ole32.lib")
#pragma comment(lib, "uuid.lib")       // PKEY_Device_FriendlyName
#endif

#ifdef _WIN32

namespace nxrt::audio {
namespace {

std::string wide_to_utf8(const wchar_t* w) {
    if (!w || !*w) return {};
    const int n = WideCharToMultiByte(CP_UTF8, 0, w, -1, nullptr, 0, nullptr, nullptr);
    if (n <= 1) return {};
    std::string out(static_cast<size_t>(n - 1), '\0');
    WideCharToMultiByte(CP_UTF8, 0, w, -1, out.data(), n, nullptr, nullptr);
    return out;
}

}  // namespace

std::vector<OutputDevice> list_output_devices() {
    std::vector<OutputDevice> out;
    // Balanced with CoUninitialize below. An existing COM mode on this thread (RPC_E_CHANGED_MODE) is kept.
    const HRESULT com = CoInitializeEx(nullptr, COINIT_MULTITHREADED);
    if (com != S_OK && com != S_FALSE && com != RPC_E_CHANGED_MODE) return out;
    const bool owns_com = com == S_OK || com == S_FALSE;

    IMMDeviceEnumerator* en = nullptr;
    if (SUCCEEDED(CoCreateInstance(__uuidof(MMDeviceEnumerator), nullptr, CLSCTX_ALL, __uuidof(IMMDeviceEnumerator),
                                   reinterpret_cast<void**>(&en))) &&
        en) {
        std::wstring default_id;
        IMMDevice* def = nullptr;
        if (SUCCEEDED(en->GetDefaultAudioEndpoint(eRender, eConsole, &def)) && def) {
            LPWSTR id = nullptr;
            if (SUCCEEDED(def->GetId(&id)) && id) {
                default_id = id;
                CoTaskMemFree(id);
            }
            def->Release();
        }

        IMMDeviceCollection* coll = nullptr;
        if (SUCCEEDED(en->EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE, &coll)) && coll) {
            UINT count = 0;
            coll->GetCount(&count);
            for (UINT i = 0; i < count; i++) {
                IMMDevice* dev = nullptr;
                if (FAILED(coll->Item(i, &dev)) || !dev) continue;

                OutputDevice d;
                LPWSTR id = nullptr;
                if (SUCCEEDED(dev->GetId(&id)) && id) {
                    d.id = id;
                    CoTaskMemFree(id);
                }
                IPropertyStore* props = nullptr;
                if (SUCCEEDED(dev->OpenPropertyStore(STGM_READ, &props)) && props) {
                    PROPVARIANT pv;
                    PropVariantInit(&pv);
                    if (SUCCEEDED(props->GetValue(PKEY_Device_FriendlyName, &pv)) && pv.vt == VT_LPWSTR) {
                        d.name = wide_to_utf8(pv.pwszVal);
                    }
                    PropVariantClear(&pv);
                    props->Release();
                }
                d.is_default = !d.id.empty() && d.id == default_id;
                out.push_back(std::move(d));
                dev->Release();
            }
            coll->Release();
        }
        en->Release();
    }

    if (owns_com) CoUninitialize();
    return out;
}

}  // namespace nxrt::audio

#else   // !_WIN32

namespace nxrt::audio {

namespace {
std::atomic<LinuxDeviceEnumerator> g_enumerator{nullptr};
}  // namespace

// Installed by ensure_sdl_audio_sink_registered() in src/gfx/audio_sdl.cpp together with the sink
// factory. nxrt itself does not link SDL headers (except in a shell-less SDL build), so enumeration
// is delegated to the shell.
void register_linux_audio_device_enumerator(LinuxDeviceEnumerator fn) {
    g_enumerator.store(fn, std::memory_order_release);
}

// Linux has no COM render endpoints: the SDL3 sink enumerates the playback devices (SDL3 picks
// PipeWire, PulseAudio or ALSA itself, so this follows whatever the host provides). The first call
// installs the factory/enumerator if no audio has started yet, so the F1 Audio page is not empty
// just because the page was opened first.
std::vector<OutputDevice> list_output_devices() {
#ifdef NXRT_AUDIO_SDL_SINK
    ensure_sdl_audio_sink_registered();
#endif
    if (LinuxDeviceEnumerator fn = g_enumerator.load(std::memory_order_acquire)) return fn();
    return {};
}

}  // namespace nxrt::audio

#endif  // _WIN32
