// SPDX-License-Identifier: GPL-3.0-or-later
// Pipeline prewarm (S10). A graphics pipeline is created the first time a draw needs its combination of shaders and baked state,
// and on the real GPU that costs from a few to a few hundred milliseconds on the render thread. Two things keep it off the frame:
//
//  * Recording. Every key a draw asks for is appended to the key file ([nvn] pipeline_keys, default pipeline_keys.bin), whether it was built,
//    linked or had to wait for its parts: the hashes of its shaders (the cache's code hashes, stable between runs) and the rest of the key
//    (formats, blend, topology ...) as plain bytes. The file is in the order the keys were first used, so the ones boot needs come first.
//  * Prewarming. At start every recorded key is queued in that order. Worker threads build each one whole with the on-disk VkPipelineCache,
//    from stand-in shaders of the shader cache (ShaderCache::load_stub: the same SPIR-V and reflection the game's own ShaderInfo gets, and the
//    same shared pipeline layout), so nothing waits for the game to set a program's shaders. The four shader parts of each key are also queued
//    for the pipeline-library threads (nvn_gpl.cpp, gpl_prebuild). When the game sets a program's shaders, the keys that use them go first.
//    A draw finds its pipeline by content (shader hashes and key bytes): it takes the finished one, links one from the parts while the whole
//    one is still being built (the whole one then replaces it), or builds it itself.
//
//  * Compute. A compute dispatch is one whole pipeline from one shader and has no parts. A compute record names that shader; the same workers
//    build it whole, ahead of the graphics keys at boot (a menu dispatch cannot run without it), and a compute shader set during the run is
//    promoted to the front immediately. The first dispatch takes the finished pipeline, or waits for the one being built; it never dispatches
//    without one and never drops the dispatch. Every compute pipeline a dispatch creates is recorded for the next run.
//
// The VkPipelineCache is also written to disk here: a background thread saves it while new pipelines appear, because a window that is
// closed ends the process without running the shutdown path. The same thread logs a summary line every 30 s.
#include <algorithm>
#include <array>

#include "nxrt/diag.h"
#include <atomic>
#include <chrono>
#include <condition_variable>
#include <cstddef>
#include <cstdio>
#include <cstring>
#include <deque>
#include <filesystem>
#include <fstream>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <unordered_map>
#include <unordered_set>
#include <vector>

#include "nxrt/config.h"
#include "nxrt/ftrace.h"
#include "nxrt/gauge.h"
#include "nxrt/log.h"
#include "nvn_gpu_internal.h"
#include "nvn_keyfile.h"
#include "nvn_pipeline.h"

namespace nxrt::nvn::be::gpu {
namespace {

constexpr const char* kTag = "nvn.prewarm";
// The record layout, the magic and the cap live in nvn_keyfile.h: shader preparation reads the same file.
using Rec = keyfile::KeyRecord;
using keyfile::kMagic;
using keyfile::kRestBytes;
using keyfile::normalise_xfb;
using keyfile::stub_key;
constexpr size_t kMaxRecords = keyfile::kMaxRecords;

inline uint64_t digest_of(const Rec& r) { return keyfile::digest(r); }
inline bool rec_of(const GraphicsKey& key, Rec* r) { return keyfile::record_of(key, r); }

// One recorded key being built ahead. Guarded by g_mu.
struct Job {
    Rec rec;
    uint64_t digest = 0;
    uint64_t code_hash = 0;                 // compute records: the compute shader's code hash (the session map's key)
    bool compute = false;                   // a compute pipeline, not a graphics key
    int state = 0;                          // 0 queued, 1 building, 2 done, 3 taken over by a draw (the worker skips it)
    bool in_queue = false, promoted = false;
    bool taken = false;                     // a draw took the whole pipeline (state 2 with no pipe is then a success, not a failure)
    bool built_ok = false;                  // the worker built a pipeline for this record (it may have gone into `up` for a linked draw)
    VkPipeline pipe = VK_NULL_HANDLE;
    VkPipelineLayout compute_layout = VK_NULL_HANDLE;   // the layout the ahead build used (a dispatch takes it only when it matches)
    std::shared_ptr<PipeUpgrade> up;        // a draw linked the key from parts meanwhile: the whole pipeline goes here and replaces that one
};

std::mutex g_mu;
std::condition_variable g_cv;
bool g_inited = false, g_enabled = true, g_stop = false;
std::string g_path;
std::vector<Rec> g_recs;
std::vector<std::shared_ptr<Job>> g_rec_jobs;                // by index in g_recs (null: recorded this session, built at its draw)
// Programs of one stage each (Pokopia binds a vertex program and a fragment program separately): a record is found by any of its stages.
std::unordered_multimap<uint64_t, size_t> g_by_any;          // any stage's hash -> index in g_recs
std::unordered_multimap<uint64_t, size_t> g_by_compute;      // compute code hash -> index in g_recs
std::unordered_map<uint64_t, std::shared_ptr<Job>> g_compute_session;   // compute shaders set this run, not yet recorded in the file
std::unordered_set<uint64_t> g_digests;                      // recorded keys
std::deque<std::shared_ptr<Job>> g_queue;                    // a job can sit in it twice (moved ahead): the second visit skips it
std::unordered_map<uint64_t, std::vector<std::shared_ptr<Job>>> g_jobs;   // by digest; a job leaves when a draw takes it or takes it over
std::vector<std::thread> g_workers;
std::thread g_saver;
PrewarmStats g_stats;

uint64_t parse_hash(const std::string& hex) {
    return keyfile::parse_hash(hex);
}

// The parts of a record, for the pipeline-library threads.
void queue_parts(const Rec& r, bool front) {
    if (keyfile::is_compute_record(r)) return;   // a compute pipeline has no graphics parts
    gpl_prebuild([r](GraphicsKey& k, const ProgLayout*& pl) { return stub_key(r, k, pl); }, front);
}

void erase_job_locked(const std::shared_ptr<Job>& j) {
    auto it = g_jobs.find(j->digest);
    if (it == g_jobs.end()) return;
    auto& vec = it->second;
    vec.erase(std::remove(vec.begin(), vec.end(), j), vec.end());
    if (vec.empty()) g_jobs.erase(it);
}

void erase_compute_locked(const std::shared_ptr<Job>& j) {
    auto it = g_compute_session.find(j->code_hash);
    if (it != g_compute_session.end() && it->second == j) g_compute_session.erase(it);
    erase_job_locked(j);
}

void load_file() {
    std::ifstream f(g_path, std::ios::binary);
    if (!f) return;
    char magic[8];
    uint32_t size = 0, pad = 0;
    f.read(magic, 8);
    f.read(reinterpret_cast<char*>(&size), 4);
    f.read(reinterpret_cast<char*>(&pad), 4);
    if (!f || std::memcmp(magic, kMagic, 8) != 0 || size != kRestBytes) {
        NXLOG_W(kTag, "%s is not a key file of this build (the record layout changed): ignored, a new one is started", g_path.c_str());
        f.close();
        std::error_code ec;
        std::filesystem::remove(g_path, ec);                 // so the next record writes a fresh header
        return;
    }
    // A process that ended during an append can leave a partial record at the tail. The complete records before it are
    // still valid; drop the tail so a later append starts on a record boundary.
    {
        std::error_code ec;
        const std::uintmax_t bytes = std::filesystem::file_size(g_path, ec);
        if (!ec && bytes >= 16) {
            const std::uintmax_t payload = bytes - 16;
            const std::uintmax_t rem = payload % sizeof(Rec);
            if (rem != 0 && payload / sizeof(Rec) <= kMaxRecords) {
                f.close();
                std::filesystem::resize_file(g_path, bytes - rem, ec);
                if (!ec) NXLOG_W(kTag, "%s: dropped %llu trailing bytes of a partial record", g_path.c_str(), static_cast<unsigned long long>(rem));
                f.open(g_path, std::ios::binary);
                if (!f || !f.seekg(16, std::ios::beg)) return;
            }
        }
    }
    Rec r;
    while (g_recs.size() < kMaxRecords && f.read(reinterpret_cast<char*>(&r), sizeof r)) {
        if (keyfile::is_compute_record(r)) {
            if (!g_digests.insert(digest_of(r)).second) continue;
            g_by_compute.emplace(r.h[0], g_recs.size());
            g_recs.push_back(r);
            continue;
        }
        normalise_xfb(r);
        if (!g_digests.insert(digest_of(r)).second) continue;
        for (uint64_t h : r.h)
            if (h) g_by_any.emplace(h, g_recs.size());
        g_recs.push_back(r);
    }
    g_stats.loaded = g_recs.size();
}

void append_record(const Rec& r) {
    bool fresh = false;
    {
        std::ifstream t(g_path, std::ios::binary | std::ios::ate);
        fresh = !t || t.tellg() < 16;
    }
    std::ofstream f(g_path, std::ios::binary | std::ios::app);
    if (!f) return;
    if (fresh) {
        const uint32_t size = static_cast<uint32_t>(kRestBytes), pad = 0;
        f.write(kMagic, 8);
        f.write(reinterpret_cast<const char*>(&size), 4);
        f.write(reinterpret_cast<const char*>(&pad), 4);
    }
    f.write(reinterpret_cast<const char*>(&r), sizeof r);
}

void worker_main() {
    log_set_thread_name("nvn-prewarm");
    set_compile_thread_priority();
    for (;;) {
        std::shared_ptr<Job> j;
        {
            std::unique_lock<std::mutex> lk(g_mu);
            g_cv.wait(lk, [] { return g_stop || !g_queue.empty(); });
            if (g_stop) return;
            j = std::move(g_queue.front());
            g_queue.pop_front();
            if (j->state != 0) continue;       // built already (it was moved ahead) or a draw took it over
            j->state = 1;
        }
        VkPipeline p = VK_NULL_HANDLE;
        bool have_stub = false;
        double build_ms = 0;
        {
            NXFT("prewarm.build");
            const auto t0 = std::chrono::steady_clock::now();
            if (j->compute) {
                const ShaderInfo* cs = nullptr;
                const ProgLayout* pl = nullptr;
                have_stub = keyfile::compute_stub(j->rec, cs, pl);
                if (have_stub) {
                    j->compute_layout = pl->layout;
                    p = build_compute_pipeline(cs, *pl);
                }
            } else {
                GraphicsKey k;
                const ProgLayout* pl = nullptr;
                have_stub = stub_key(j->rec, k, pl);
                if (have_stub) p = build_graphics_pipeline(k, *pl);
            }
            build_ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
        }
        {
            std::lock_guard<std::mutex> lk(g_mu);
            j->state = 2;
            if (p) {
                j->built_ok = true;
                ++g_stats.built;
                if (j->compute) ++g_stats.compute_built;
                // A create this fast did not compile anything: the driver already had the blob from its on-disk
                // VkPipelineCache. A slow one is the shader compile the prewarm exists to move off the frame.
                if (build_ms < keyfile::kDriverCacheHitMs) ++g_stats.built_warm;
                else ++g_stats.built_compiled;
            } else if (!have_stub && shader_cache().is_open()) {
                // The record names a shader the translated cache has no .spv for: an unknown pipeline, not a build
                // failure. The draw discovers it at first use (and Play appends the record it actually asks for).
                ++g_stats.missing;
                if (j->compute) ++g_stats.compute_missing;
            } else {
                ++g_stats.failed;
                if (j->compute) ++g_stats.compute_failed;
            }
            if (j->up) {                       // a draw linked it meanwhile: this one replaces the linked one (gpl_take_upgrade)
                j->up->pipe = p;
                j->up->state.store(1, std::memory_order_release);
                j->up.reset();
            } else {
                j->pipe = p;
            }
        }
        g_cv.notify_all();
        compile_pace_after_build();         // yield to the guest while frames flow after the boot window
    }
}

// The summary line every 30 s: what was deferred, built at the draw and built in the background since the last one (session totals in brackets).
void log_summary_locked() {
    struct Snap { uint64_t deferred = 0, linked = 0, whole_draw = 0, whole_bg = 0, parts_bg = 0, upgrades = 0; };
    static Snap last;
    const GplStats g = gpl_stats();
    Snap now;
    now.deferred = g.draws_deferred;
    now.linked = g.linked;
    now.whole_draw = pipelines_built_at_draw();
    now.whole_bg = g_stats.built;
    now.parts_bg = g.parts_ahead;
    now.upgrades = g.upgrades_done;
    size_t waiting = 0;
    for (const auto& j : g_rec_jobs)
        if (j && j->state <= 1) ++waiting;
    auto d = [](uint64_t a, uint64_t b) { return static_cast<unsigned long long>(a - b); };
    auto u = [](uint64_t a) { return static_cast<unsigned long long>(a); };
    NXLOG_I("nvn.pipe", "pipelines, last 30 s (session): draws deferred %llu (%llu), linked at the draw %llu (%llu), built whole at the draw %llu (%llu); "
                        "background builds %llu (%llu): whole %llu, parts %llu, upgrades %llu; keys known %zu (%llu from the file, %llu new), %zu still to build",
            d(now.deferred, last.deferred), u(now.deferred), d(now.linked, last.linked), u(now.linked), d(now.whole_draw, last.whole_draw), u(now.whole_draw),
            d(now.whole_bg + now.parts_bg + now.upgrades, last.whole_bg + last.parts_bg + last.upgrades), u(now.whole_bg + now.parts_bg + now.upgrades),
            d(now.whole_bg, last.whole_bg), d(now.parts_bg, last.parts_bg), d(now.upgrades, last.upgrades), g_recs.size(), u(g_stats.loaded), u(g_stats.recorded),
            waiting);
    last = now;
}

void saver_main() {
    log_set_thread_name("nvn-cache-save");
    std::unique_lock<std::mutex> lk(g_mu);
    uint64_t logged = 0;
    auto next_summary = std::chrono::steady_clock::now() + std::chrono::seconds(30);
    auto next_cache_save = std::chrono::steady_clock::now() + std::chrono::seconds(30);
    while (!g_stop) {
        g_cv.wait_for(lk, std::chrono::seconds(2), [] { return g_stop; });
        if (g_stop) break;
        const auto now_tp = std::chrono::steady_clock::now();
        const uint64_t sig = g_stats.recorded + g_stats.queued * 3 + g_stats.built * 5 + g_stats.taken * 7 + g_stats.waited * 11 + g_stats.claimed * 13 +
                             g_stats.linked_meanwhile * 17 + g_stats.promoted * 19 + g_stats.missing * 23;
        if (sig != logged) {                       // the process may end without a shutdown: say what the prewarm did while it runs
            logged = sig;
            NXLOG_I(kTag, "prewarm so far: %llu recorded, %llu loaded, %llu queued (%llu moved ahead), %llu built ahead (%llu warm, %llu compiled, %llu failed, %llu without a translated shader), "
                          "%llu taken by draws (%llu waited %.1f ms), %llu linked from parts while building, %llu built by the draw itself",
                    static_cast<unsigned long long>(g_stats.recorded), static_cast<unsigned long long>(g_stats.loaded), static_cast<unsigned long long>(g_stats.queued),
                    static_cast<unsigned long long>(g_stats.promoted), static_cast<unsigned long long>(g_stats.built),
                    static_cast<unsigned long long>(g_stats.built_warm), static_cast<unsigned long long>(g_stats.built_compiled),
                    static_cast<unsigned long long>(g_stats.failed), static_cast<unsigned long long>(g_stats.missing),
                    static_cast<unsigned long long>(g_stats.taken), static_cast<unsigned long long>(g_stats.waited), g_stats.wait_ms,
                    static_cast<unsigned long long>(g_stats.linked_meanwhile), static_cast<unsigned long long>(g_stats.claimed));
        }
        gpl_progress_log();
        if (now_tp >= next_summary) {
            next_summary += std::chrono::seconds(30);
            log_summary_locked();
        }
        // Save the pipeline cache every 30 s when dirty. The periodic save is non-blocking: while pipeline compiles
        // hold the cache shared it skips and tries again on the next tick, so a waiting writer never stalls new
        // compiles on Windows. Shutdown and explicit flushes still save with the blocking path.
        if (now_tp >= next_cache_save && pipeline_cache_dirty()) {
            lk.unlock();
            const bool saved = pipeline_cache_save_periodic();
            lk.lock();
            next_cache_save = now_tp + (saved ? std::chrono::seconds(30) : std::chrono::seconds(2));
        }
    }
}

}  // namespace

void prewarm_init() {
    // Read [nvn] gpl before anything is queued. It used to be consulted lazily by the first draw, which is after the prewarm has
    // already queued every recorded key: on a machine that dies during the first-frame pipeline batch, the "pipeline libraries off"
    // line never appeared and the switch looked ignored (#154). One call here, and the choice is in the log at boot.
    gpl_active();
    std::vector<Rec> parts;
    {
        std::lock_guard<std::mutex> lk(g_mu);
        if (g_inited) return;
        g_inited = true;
        g_stop = false;
        g_enabled = config_get_bool("nvn", "prewarm", true);
        g_path = config_get_str("nvn", "pipeline_keys", "pipeline_keys.bin");
        if (!g_enabled || g_path.empty()) {
            g_enabled = false;
            return;
        }
        load_file();
        // [nvn] prewarm_boot = false: a key waits until the game sets one of its shaders (the old behaviour)
        const bool boot = config_get_bool("nvn", "prewarm_boot", true);
        g_rec_jobs.resize(g_recs.size());
        size_t compute_recs = 0;
        for (size_t i = 0; i < g_recs.size(); ++i) {
            auto j = std::make_shared<Job>();
            j->rec = g_recs[i];
            j->digest = digest_of(j->rec);
            j->compute = keyfile::is_compute_record(j->rec);
            j->code_hash = j->compute ? j->rec.h[0] : 0;
            if (j->compute) ++compute_recs;
            g_rec_jobs[i] = j;
            g_jobs[j->digest].push_back(j);
            if (boot) {
                j->in_queue = true;
                g_queue.push_back(j);
                if (j->compute) ++g_stats.compute_queued;
                else parts.push_back(j->rec);
            }
        }
        g_stats.queued = boot ? g_recs.size() : 0;
        // Compute pipelines are the expensive ones (one shader, one whole create) and a menu dispatch cannot proceed without
        // one, so the recorded compute keys go before the graphics keys at boot. Their file order is otherwise first use.
        if (boot)
            std::stable_partition(g_queue.begin(), g_queue.end(), [](const std::shared_ptr<Job>& j) { return j->compute; });
        const unsigned hw = std::max(1u, std::thread::hardware_concurrency());
        const int64_t want = std::clamp<int64_t>(config_get_int("nvn", "prewarm_threads", std::clamp<int64_t>(hw / 6, 1, 4)), 1, 8);
        for (int64_t i = 0; i < want; ++i) g_workers.emplace_back(worker_main);
        g_saver = std::thread(saver_main);
        NXLOG_I(kTag, "prewarm: %zu recorded pipelines from %s (%zu compute), %zu worker threads; %s", g_recs.size(), g_path.c_str(), compute_recs,
                g_workers.size(), boot ? "all queued from boot, the recorded compute keys first, the rest in the order they were first used" : "each queued when the game sets one of its shaders ([nvn] prewarm_boot is false)");
    }
    for (const Rec& r : parts) queue_parts(r, false);           // outside g_mu: the pipeline-library side takes its own lock
}

void prewarm_record(const GraphicsKey& key) {
    Rec r;
    if (!rec_of(key, &r)) return;                               // the record has no room for tessellation stages
    std::lock_guard<std::mutex> lk(g_mu);
    if (!g_enabled) return;
    if (g_recs.size() >= kMaxRecords || !g_digests.insert(digest_of(r)).second) return;
    g_recs.push_back(r);
    g_rec_jobs.push_back(nullptr);                              // built or linked at its draw this session
    ++g_stats.recorded;
    append_record(r);
}

void prewarm_record_compute(const ShaderInfo* cs) {
    Rec r;
    if (!keyfile::record_of_compute(cs, &r)) return;
    std::lock_guard<std::mutex> lk(g_mu);
    if (!g_enabled) return;
    if (g_recs.size() >= kMaxRecords || !g_digests.insert(digest_of(r)).second) return;
    g_recs.push_back(r);
    g_rec_jobs.push_back(nullptr);                              // built at its first dispatch this session
    ++g_stats.recorded;
    ++g_stats.compute_recorded;
    append_record(r);
    NXLOG_I(kTag, "compute %s: recorded for the next run", cs->hash.c_str());
}

// A compute shader was set (nvnProgramSetShaders): build its pipeline on a worker now, ahead of the first dispatch. A recorded
// compute key that is still queued is moved to the front instead. The dispatch takes the finished pipeline; nothing is dropped.
void prewarm_compute_program(const ShaderInfo* cs) {
    if (!cs || cs->stage != ShaderStage::Compute) return;
    Rec r;
    if (!keyfile::record_of_compute(cs, &r)) return;
    prewarm_init();
    std::unique_lock<std::mutex> lk(g_mu);
    if (!g_enabled || g_stop) return;
    bool promoted = false;
    auto range = g_by_compute.equal_range(r.h[0]);
    for (auto it = range.first; it != range.second; ++it) {
        const std::shared_ptr<Job>& j = g_rec_jobs[it->second];
        if (!j || j->state != 0 || j->promoted) continue;
        j->promoted = true;
        if (!j->in_queue) {
            j->in_queue = true;
            ++g_stats.queued;
        }
        g_queue.push_front(j);
        ++g_stats.promoted;
        ++g_stats.compute_queued;
        promoted = true;
    }
    if (promoted) {
        g_cv.notify_all();
        return;
    }
    const uint64_t digest = digest_of(r);
    if (g_jobs.find(digest) != g_jobs.end()) return;   // a recorded job is queued, building or finished: the dispatch takes it
    if (g_digests.count(digest)) return;               // recorded at a dispatch this session and already built then
    auto it = g_compute_session.find(r.h[0]);
    if (it != g_compute_session.end()) {
        const std::shared_ptr<Job>& j = it->second;
        if (j->state == 0 && !j->promoted) {
            j->promoted = true;
            g_queue.push_front(j);
            g_cv.notify_all();
        }
        return;
    }
    auto j = std::make_shared<Job>();
    j->rec = r;
    j->digest = digest_of(r);
    j->code_hash = r.h[0];
    j->compute = true;
    j->in_queue = true;
    g_compute_session[r.h[0]] = j;
    g_queue.push_front(j);
    ++g_stats.queued;
    ++g_stats.compute_queued;
    g_cv.notify_all();
    NXLOG_I(kTag, "compute %s: pipeline queued ahead of its first dispatch", cs->hash.c_str());
}

bool prewarm_take_compute(const ShaderInfo* cs, VkPipelineLayout live_layout, VkPipeline* out) {
    Rec want;
    if (!keyfile::record_of_compute(cs, &want)) return false;
    std::unique_lock<std::mutex> lk(g_mu);
    if (!g_enabled) return false;
    std::shared_ptr<Job> j;
    auto sit = g_compute_session.find(want.h[0]);
    if (sit != g_compute_session.end()) j = sit->second;
    if (!j) {
        auto it = g_jobs.find(digest_of(want));
        if (it == g_jobs.end()) return false;
        for (const auto& e : it->second)
            if (std::memcmp(&e->rec, &want, sizeof want) == 0) { j = e; break; }
    }
    if (!j) return false;
    for (;;) {
        if (j->state == 2) {
            erase_compute_locked(j);
            if (!j->pipe || j->compute_layout != live_layout) {
                if (j->pipe) vkDestroyPipeline(vkdev(), j->pipe, nullptr);   // never handed out: another layout than this dispatch needs
                return false;
            }
            *out = j->pipe;
            j->pipe = VK_NULL_HANDLE;
            ++g_stats.taken;
            ++g_stats.compute_taken;
            return true;
        }
        if (j->state == 3) return false;
        if (j->state == 0) {                                     // still queued: build it here instead of waiting behind others
            j->state = 3;
            erase_compute_locked(j);
            ++g_stats.claimed;
            ++g_stats.compute_claimed;
            return false;
        }
        const auto t0 = std::chrono::steady_clock::now();        // being built: wait for it (never dispatch before the pipeline exists)
        {
            NXFT("prewarm.wait.compute");
            g_cv.wait(lk, [&] { return j->state == 2 || g_stop; });
        }
        const double ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
        g_stats.wait_ms += ms;
        g_stats.compute_wait_ms += ms;
        ++g_stats.waited;
        ++g_stats.compute_waited;
        if (j->state != 2) return false;
    }
}

bool prewarm_covers_program(const ShaderInfo* const stages[6]) {
    if (!stages || stages[3] || stages[4]) return false;        // tessellated programs are not recorded
    prewarm_init();
    const uint64_t h[3] = {stages[0] ? parse_hash(stages[0]->hash) : 0, stages[1] ? parse_hash(stages[1]->hash) : 0,
                           stages[2] ? parse_hash(stages[2]->hash) : 0};
    if (!h[0] && !h[1] && !h[2]) return false;
    std::lock_guard<std::mutex> lk(g_mu);
    if (!g_enabled) return false;
    for (int i = 0; i < 3; ++i) {
        if (!h[i]) continue;
        auto range = g_by_any.equal_range(h[i]);
        for (auto it = range.first; it != range.second; ++it) {
            const std::shared_ptr<Job>& j = g_rec_jobs[it->second];
            const Rec& r = g_recs[it->second];
            if (!j) continue;
            // A finished record with no pipeline and no draw that took one is a failed build or a shader the cache
            // cannot translate: it does not cover the program, so the ordinary part path may still run ahead. A build
            // delivered through `up` (a draw linked from parts meanwhile) has built_ok set and still covers it.
            if (j->state == 2 && !j->pipe && !j->taken && !j->built_ok) continue;
            // g_by_any finds a record by any one stage. Coverage needs the exact program: another key that only shares a
            // stage does not build this program's pipeline.
            if (r.h[0] == h[0] && r.h[1] == h[1] && r.h[2] == h[2]) return true;
        }
    }
    return false;
}

size_t prewarm_program(const ShaderInfo* const stages[6]) {
    if (!stages || stages[3] || stages[4]) return 0;            // tessellated programs are not recorded
    prewarm_init();
    std::vector<Rec> ahead;
    {
        std::lock_guard<std::mutex> lk(g_mu);
        if (!g_enabled || g_stop) return 0;
        // The game is about to draw with these shaders: every recorded key that has one of them goes first in line.
        for (int i = 0; i < 3; ++i) {
            if (!stages[i]) continue;
            auto range = g_by_any.equal_range(parse_hash(stages[i]->hash));
            for (auto it = range.first; it != range.second; ++it) {
                const std::shared_ptr<Job>& j = g_rec_jobs[it->second];
                if (!j || j->state != 0 || j->promoted) continue;
                j->promoted = true;
                if (!j->in_queue) {
                    j->in_queue = true;
                    ++g_stats.queued;
                }
                g_queue.push_front(j);
                ++g_stats.promoted;
                ahead.push_back(j->rec);
            }
        }
    }
    if (ahead.empty()) return 0;
    g_cv.notify_all();
    for (const Rec& r : ahead) queue_parts(r, true);
    return ahead.size();
}

bool prewarm_take(const GraphicsKey& key, VkPipeline* out, const std::function<bool()>& can_link, std::shared_ptr<PipeUpgrade>* later) {
    Rec want;
    if (!rec_of(key, &want)) return false;
    const uint64_t digest = digest_of(want);
    std::unique_lock<std::mutex> lk(g_mu);
    if (!g_enabled) return false;
    std::shared_ptr<Job> j;
    {
        auto it = g_jobs.find(digest);
        if (it == g_jobs.end()) return false;
        for (const auto& e : it->second)
            if (std::memcmp(&e->rec, &want, sizeof want) == 0) { j = e; break; }
    }
    if (!j) return false;
    bool asked = false;
    for (;;) {
        if (j->state == 2) {
            erase_job_locked(j);
            if (!j->pipe) return false;                          // the build failed: the draw tries itself
            *out = j->pipe;
            j->pipe = VK_NULL_HANDLE;
            j->taken = true;
            ++g_stats.taken;
            return true;
        }
        if (j->state == 3) return false;
        if (!asked && can_link && later) {                       // queued or building: can the draw link it from its parts now?
            asked = true;
            lk.unlock();
            const bool link = can_link();                        // takes the module and pipeline-library locks
            lk.lock();
            if (j->state == 2 || j->state == 3) continue;
            if (link) {
                j->up = std::make_shared<PipeUpgrade>();
                *later = j->up;
                erase_job_locked(j);
                ++g_stats.linked_meanwhile;
                return false;
            }
        }
        if (j->state == 0) {                                     // still queued: build it here instead of behind the others
            j->state = 3;
            erase_job_locked(j);
            ++g_stats.claimed;
            return false;
        }
        const auto t0 = std::chrono::steady_clock::now();        // being built: wait for it
        {
            NXFT("prewarm.wait");
            g_cv.wait(lk, [&] { return j->state == 2 || g_stop; });
        }
        g_stats.wait_ms += std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
        ++g_stats.waited;
        if (j->state != 2) return false;
    }
}

// [nvn] spv_hot: the words a shader was built with changed under the running game, so the pipelines of the key file (and the parts built
// ahead from stand-in shaders) were made from words that no longer exist. None of them is taken this run: the draws build what they need
// from the files as they are now.
void prewarm_hot_disable() {
    std::lock_guard<std::mutex> lk(g_mu);
    g_enabled = false;
}

void prewarm_request_stop() {
    {
        std::lock_guard<std::mutex> lk(g_mu);
        g_stop = true;
        g_queue.clear();
    }
    g_cv.notify_all();
}

void prewarm_shutdown() {
    std::vector<std::thread> workers;
    std::thread saver;
    {
        std::lock_guard<std::mutex> lk(g_mu);
        if (!g_inited) return;
        g_stop = true;
        workers.swap(g_workers);
        saver = std::move(g_saver);
        g_queue.clear();
    }
    g_cv.notify_all();
    for (auto& t : workers) t.join();
    if (saver.joinable()) saver.join();
    std::lock_guard<std::mutex> lk(g_mu);
    for (auto& [h, vec] : g_jobs)
        for (auto& j : vec)
            if (j->state == 2 && j->pipe) vkDestroyPipeline(vkdev(), j->pipe, nullptr);     // built and never used
    for (auto& [hash, j] : g_compute_session)
        if (j->state == 2 && j->pipe) vkDestroyPipeline(vkdev(), j->pipe, nullptr);
    g_jobs.clear();
    g_compute_session.clear();
    NXLOG_I(kTag, "prewarm: %llu recorded (%llu compute), %llu loaded, %llu queued, %llu built ahead (%llu warm from the driver cache, %llu compiled, %llu failed, %llu without a translated shader), "
                  "%llu taken (%llu waited %.1f ms), %llu compute taken (%llu waited %.1f ms), %llu linked from parts while building, %llu taken over by a draw",
            static_cast<unsigned long long>(g_stats.recorded), static_cast<unsigned long long>(g_stats.compute_recorded),
            static_cast<unsigned long long>(g_stats.loaded), static_cast<unsigned long long>(g_stats.queued),
            static_cast<unsigned long long>(g_stats.built), static_cast<unsigned long long>(g_stats.built_warm),
            static_cast<unsigned long long>(g_stats.built_compiled), static_cast<unsigned long long>(g_stats.failed),
            static_cast<unsigned long long>(g_stats.missing), static_cast<unsigned long long>(g_stats.taken),
            static_cast<unsigned long long>(g_stats.waited), g_stats.wait_ms,
            static_cast<unsigned long long>(g_stats.compute_taken), static_cast<unsigned long long>(g_stats.compute_waited), g_stats.compute_wait_ms,
            static_cast<unsigned long long>(g_stats.linked_meanwhile), static_cast<unsigned long long>(g_stats.claimed));
    g_inited = false;
    g_stats = PrewarmStats{};
    g_recs.clear();
    g_rec_jobs.clear();
    g_by_any.clear();
    g_by_compute.clear();
    g_digests.clear();
}

PrewarmStats prewarm_stats() {
    std::lock_guard<std::mutex> lk(g_mu);
    return g_stats;
}

// A device loss or a freeze report should say whether the prewarm was still building. #32 lost the device 40 s into a
// boss fight, right while the workers had 6242 pipeline parts to build, and nothing in the report could show that - it
// only showed the driver stack. This line goes into both dumps through diag_add_report().
static std::string prewarm_report() {
    const PrewarmStats s = prewarm_stats();
    const uint64_t done = s.built + s.claimed;
    const uint64_t outstanding = s.queued > done ? s.queued - done : 0;
    char buf[420];
    std::snprintf(buf, sizeof buf,
                  "pipeline prewarm: %llu queued, %llu built ahead (%llu compute; %llu warm, %llu compiled, %llu failed, %llu without a translated shader), %llu taken (%llu compute), %llu built by the draw,"
                  " %llu still outstanding%s\n",
                  static_cast<unsigned long long>(s.queued), static_cast<unsigned long long>(s.built),
                  static_cast<unsigned long long>(s.compute_built), static_cast<unsigned long long>(s.built_warm),
                  static_cast<unsigned long long>(s.built_compiled), static_cast<unsigned long long>(s.failed),
                  static_cast<unsigned long long>(s.missing), static_cast<unsigned long long>(s.taken),
                  static_cast<unsigned long long>(s.compute_taken), static_cast<unsigned long long>(s.claimed),
                  static_cast<unsigned long long>(outstanding),
                  outstanding ? " (the workers were still building when this was written)" : "");
    return buf;
}
const bool prewarm_report_registered = (diag_add_report(prewarm_report), true);

// The game set a program's shaders: its recorded pipelines go first in line. Programs with both a vertex and a fragment shader also get
// their shader parts queued by the pipeline-library side when the key file has nothing for them. A compute program queues its one
// pipeline so the first dispatch does not have to compile it on the render thread.
void prewarm_program_shaders(const ShaderInfo* const stages[6]) {
    if (stages && stages[5]) {
        prewarm_compute_program(stages[5]);
        return;
    }
    // Coverage must not depend on whether the recorded jobs were still queued when the game set the shaders: once the
    // prewarm has built them they are state 2 and a promotion count would be zero, which used to queue the same
    // program's shader parts again although its whole pipeline was already ready.
    const bool covered = prewarm_covers_program(stages);
    prewarm_program(stages);
    gpl_program(stages, covered);
}

void flush_caches() { pipeline_cache_flush(); }

void flush_caches_for_exit() {
    prewarm_request_stop();
    gpl_request_stop();
    pipeline_cache_flush_bounded(5000);
}

// Gauges (nxrt/gauge.h). The callbacks take g_mu; they are removed before the containers they read are destroyed.
namespace {
struct PrewarmGauges {
    PrewarmGauges() {
        nxrt::gauge_register("nvn.prewarm.records", [] {
            std::lock_guard<std::mutex> lk(g_mu);
            return static_cast<int64_t>(g_recs.size());
        });
        nxrt::gauge_register("nvn.prewarm.records.bytes", [] {
            std::lock_guard<std::mutex> lk(g_mu);
            return static_cast<int64_t>(g_recs.size() * sizeof(Rec));
        });
        nxrt::gauge_register("nvn.prewarm.digests", [] {
            std::lock_guard<std::mutex> lk(g_mu);
            return static_cast<int64_t>(g_digests.size());
        });
        nxrt::gauge_register("nvn.prewarm.queue", [] {
            std::lock_guard<std::mutex> lk(g_mu);
            return static_cast<int64_t>(g_queue.size());
        });
        nxrt::gauge_register("nvn.prewarm.jobs", [] {
            std::lock_guard<std::mutex> lk(g_mu);
            return static_cast<int64_t>(g_jobs.size());
        });
    }
    ~PrewarmGauges() {
        for (const char* n : {"nvn.prewarm.records", "nvn.prewarm.records.bytes", "nvn.prewarm.digests", "nvn.prewarm.queue", "nvn.prewarm.jobs"})
            nxrt::gauge_unregister(n);
    }
};
PrewarmGauges g_prewarm_gauges;
}  // namespace

}  // namespace nxrt::nvn::be::gpu
