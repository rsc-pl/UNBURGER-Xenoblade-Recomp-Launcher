// SPDX-License-Identifier: GPL-3.0-or-later
//! Native precompiled-header tests.
//!
//! Zig's content-addressed cache can return an old module PCH with a fresh file mtime: clang then
//! rejects every `-include-pch` with
//! `funcs.h has been modified since the precompiled header was built`. These tests build a
//! synthetic, fully lifted install and run the *real* prepared adapter (base + link + Python +
//! native-host patches) against it:
//!
//! 1. a clean link writes the patched executable and records the full link hash;
//! 2. a no-change rerun keeps the validated executable;
//! 3. touching `funcs.h` without changing its bytes rebuilds only the PCH (no module-wide `.o`
//!    invalidation);
//! 4. changing `funcs.h` rebuilds the PCH and only that module's objects;
//! 5. a changed lift selects a new object directory and a new executable;
//! 6. a forged stale PCH is detected at compile time, rebuilt once, and the compile is retried;
//! 7. the manifest `link` equals the patched lift's full `link_inputs_hash`.
//!
//! Every fixture lives under the system temp directory and is removed on drop. The tests skip
//! when Zig, a native Python, or the read-only reference engine is absent. They never touch a real
//! install, use the network, or call `sudo`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use serde_json::{json, Value};

use launcher_core::setup::{find_native_python, find_native_zig, prepare_adapter};

static NEXT: AtomicU64 = AtomicU64::new(0);
/// The fixtures share Zig's global cache, so run them one at a time; this also keeps the test
/// jobs from oversubscribing the machine.
static SERIAL: Mutex<()> = Mutex::new(());

const MODULES: [&str; 7] = [
    "main", "sdk", "subsdk0", "subsdk1", "subsdk2", "subsdk3", "rtld",
];
const CPU: &str = "x86_64+cx16+fma";

struct Fixture {
    root: PathBuf,
    script: PathBuf,
    zig: PathBuf,
    python: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../..")
}

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

fn touch(path: &Path) {
    let status = Command::new("touch").arg(path).status().unwrap();
    assert!(status.success(), "touch {}", path.display());
}

fn set_mtime_seconds(path: &Path, seconds: u64) {
    let status = Command::new("touch")
        .arg("-d")
        .arg(format!("@{seconds}"))
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "set mtime {}", path.display());
}

fn mtime_seconds(path: &Path) -> u64 {
    fs::metadata(path)
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn build_runtime(root: &Path, zig: &Path) -> bool {
    let source = root.join("work/rt.c");
    write(
        &source,
        "__declspec(dllexport) int xc2_rt_export(void) { return 42; }\n",
    );
    let dll = root.join("app/runtime/xc2_rt.dll");
    let lib = root.join("app/runtime/xc2_rt.lib");
    fs::create_dir_all(dll.parent().unwrap()).unwrap();
    let output = Command::new(zig)
        .args([
            "build-lib",
            "-target",
            "x86_64-windows-gnu",
            "-dynamic",
            "-O",
            "ReleaseFast",
            "-lc",
            "--name",
            "xc2_rt",
        ])
        .arg(format!("-femit-bin={}", dll.display()))
        .arg(format!("-femit-implib={}", lib.display()))
        .arg(&source)
        // Keep Zig out of the user's `$HOME/.cache/zig` and the repository; the fixture owns
        // both caches and removes them on drop.
        .env("ZIG_GLOBAL_CACHE_DIR", root.join("zig-global-cache"))
        .env("ZIG_LOCAL_CACHE_DIR", root.join("zig-local-cache"))
        .current_dir(root)
        .output()
        .expect("run zig build-lib");
    if !output.status.success() {
        eprintln!(
            "skipping: synthetic xc2_rt.dll could not be built: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        return false;
    }
    dll.is_file() && lib.is_file()
}

fn create_fixture(tag: &str) -> Option<Fixture> {
    let zig = find_native_zig(None, true)?;
    let python = find_native_python(None, true)?;
    let base = repo_root().join("runtime-native/vendor/xc2/setup/xc2_setup.py");
    assert!(
        base.is_file(),
        "the pinned reference engine is absent at {}; it ships with the public tree",
        base.display()
    );
    let root = std::env::temp_dir().join(format!(
        "xc2-pch-{tag}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("app")).unwrap();

    // package_tools() only probes these three sentinels; the native link never executes the
    // Windows copies.
    write(&root.join("app/tools/python/python.exe"), "MZ fixture\n");
    write(&root.join("app/tools/build/zig/zig.exe"), "MZ fixture\n");
    if !build_runtime(&root, &zig) {
        let _ = fs::remove_dir_all(&root);
        return None;
    }

    let include = root.join("app/third_party/nxrecomp/recomp/include");
    write(
        &include.join("nxrecomp/cxx.h"),
        "#pragma once\nnamespace nxrecomp { struct Cxx {}; }\n",
    );
    // The upstream tool hash walks this directory.
    write(
        &root.join("app/third_party/nxrecomp/recomp/nxrecomp/tool.py"),
        "# fixture lifter\n",
    );
    write(
        &root.join("app/xc2/src/xc2_stub.cpp"),
        "#include <cstdint>\nextern \"C\" __declspec(dllimport) int xc2_rt_export(void);\nint main() { return xc2_rt_export(); }\n",
    );
    write(&root.join("app/xc2/src/xc2_modules.h"), "");

    for module in MODULES {
        let dir = root.join("build/lift").join(module);
        fs::create_dir_all(&dir).unwrap();
        write(
            &dir.join("funcs.h"),
            if module == "sdk" {
                "#pragma once\nstruct SdkDecl { int value; };\n"
            } else {
                "#pragma once\n"
            },
        );
        write(
            &dir.join(format!("module_{module}.cpp")),
            &format!(
                "#include <nxrecomp/cxx.h>\n#include \"funcs.h\"\nextern \"C\" __declspec(dllexport) const char xc2_marker_{module}[] = \"patched-{module}\";\n"
            ),
        );
        if module == "sdk" {
            for shard in 0..2 {
                write(
                    &dir.join(format!("c_{shard:04}.cpp")),
                    &format!(
                        "#include <nxrecomp/cxx.h>\n#include \"funcs.h\"\nextern \"C\" int c_sdk_{shard}() {{ return {shard}; }}\n"
                    ),
                );
            }
        }
    }

    let mut modules = serde_json::Map::new();
    for module in MODULES {
        modules.insert(
            module.to_string(),
            Value::String(format!("module-{module}-v1")),
        );
    }
    write(
        &root.join("build/install-manifest.json"),
        &serde_json::to_string_pretty(&json!({
            "version": 1,
            "lift": { "tool": "fixture-tool", "modules": modules },
        }))
        .unwrap(),
    );

    prepare_adapter(&base, &root).expect("prepare the real fixed adapter");
    let script = launcher_core::setup::adapter_work_path(&root);
    Some(Fixture {
        root,
        script,
        zig,
        python,
    })
}

impl Fixture {
    fn run(&self) -> Output {
        Command::new(&self.python)
            .arg("-u")
            .arg(&self.script)
            .arg("--linux-link")
            .arg("--install")
            .arg(&self.root)
            .arg("--jobs")
            .arg("2")
            .arg("--zig")
            .arg(&self.zig)
            .arg("--cpu")
            .arg(CPU)
            .env("XC2_PYTHON", &self.python)
            .env("ZIG_GLOBAL_CACHE_DIR", self.root.join("zig-global-cache"))
            .env("ZIG_LOCAL_CACHE_DIR", self.root.join("zig-local-cache"))
            .current_dir(&self.root)
            .output()
            .expect("run the native link adapter")
    }

    fn assert_ok(&self, output: &Output) {
        let text = combined(output);
        assert!(output.status.success(), "native link failed:\n{text}");
    }

    fn manifest(&self) -> Value {
        serde_json::from_slice(&fs::read(self.root.join("build/install-manifest.json")).unwrap())
            .unwrap()
    }

    fn manifest_link(&self) -> String {
        self.manifest()
            .get("link")
            .and_then(Value::as_str)
            .unwrap()
            .to_string()
    }

    fn set_manifest_link(&self, value: &str) {
        let path = self.root.join("build/install-manifest.json");
        let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        manifest["link"] = Value::String(value.to_string());
        write(&path, &serde_json::to_string_pretty(&manifest).unwrap());
    }

    fn obj_dirs(&self) -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = fs::read_dir(self.root.join("build/obj-zig-linux"))
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir())
                    .collect()
            })
            .unwrap_or_default();
        dirs.sort();
        dirs
    }

    fn latest_obj(&self) -> PathBuf {
        let mut dirs = self.obj_dirs();
        dirs.sort_by_key(|path| {
            fs::metadata(path)
                .and_then(|meta| meta.modified())
                .unwrap_or(UNIX_EPOCH)
        });
        dirs.last().cloned().expect("an object directory")
    }

    fn exe_bytes(&self) -> Vec<u8> {
        fs::read(self.root.join("xc2_boot.exe")).unwrap()
    }

    fn contains_marker(&self, marker: &str) -> bool {
        self.exe_bytes()
            .windows(marker.len())
            .any(|window| window == marker.as_bytes())
    }

    fn expected_link(&self) -> String {
        let script = self.script.clone();
        let manifest = self.root.join("build/install-manifest.json");
        let repo = self.root.join("app");
        let install = self.root.clone();
        let rtlib = self.root.join("app/runtime/xc2_rt.lib");
        let cpu = CPU;
        let code = format!(
            "import importlib.util,json\n\
             spec=importlib.util.spec_from_file_location('xc2',{script:?})\n\
             m=importlib.util.module_from_spec(spec)\n\
             spec.loader.exec_module(m)\n\
             man=json.load(open({manifest:?}))\n\
             print(m.link_inputs_hash({repo:?},{install:?},{rtlib:?},man['lift'],{cpu:?}))\n"
        );
        let output = Command::new(&self.python)
            .arg("-c")
            .arg(code)
            .output()
            .expect("compute the expected link hash");
        assert!(
            output.status.success(),
            "hash helper failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn forge_pch_stamp(&self, module: &str) {
        let helper = self.root.join("work/forge_pch_stamp.py");
        write(
            &helper,
            "import importlib.util,json,sys\n\
             from pathlib import Path\n\
             script,mod,pchdir,repo,zig,cpu=sys.argv[1:7]\n\
             spec=importlib.util.spec_from_file_location('xc2',script)\n\
             m=importlib.util.module_from_spec(spec)\n\
             spec.loader.exec_module(m)\n\
             flags=[zig,'c++','-target','x86_64-windows-gnu','-mcpu='+cpu]+m.ZIG_FLAGS[2:]\n\
             state=m._native_pch_state(Path(mod)/'funcs.h',Path(repo)/'third_party/nxrecomp/recomp/include/nxrecomp/cxx.h',Path(pchdir)/'nx_pch.h',m._native_pch_tool_signature(zig,flags))\n\
             (Path(pchdir)/'nx_pch.h.stamp').write_text(json.dumps(state,sort_keys=True)+'\\n')\n",
        );
        let obj = self.latest_obj();
        let output = Command::new(&self.python)
            .arg(&helper)
            .arg(&self.script)
            .arg(self.root.join("build/lift").join(module))
            .arg(obj.join(module))
            .arg(self.root.join("app"))
            .arg(&self.zig)
            .arg(CPU)
            .output()
            .expect("forge the PCH stamp");
        assert!(
            output.status.success(),
            "forge helper failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

fn combined(output: &Output) -> String {
    format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn fixture(tag: &str) -> Fixture {
    create_fixture(tag).unwrap_or_else(|| {
        panic!(
            "the native adapter fixture could not be built; a native Linux Zig and a native Python \
             are documented build prerequisites (see docs/TESTING.md)"
        )
    })
}

#[test]
fn clean_native_link_writes_the_patched_executable() {
    let _guard = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let fx = fixture("clean");
    let output = fx.run();
    fx.assert_ok(&output);
    for module in MODULES {
        assert!(
            fx.contains_marker(&format!("patched-{module}")),
            "the exe is missing the lifted {module} marker"
        );
    }
    assert!(fx.root.join("xc2_rt.dll").is_file());
    assert!(fx.root.join("build/link-stamp.json").is_file());
    let sdk = fx.latest_obj().join("sdk");
    assert!(sdk.join("nx_pch.h.pch").is_file(), "PCH must be built");
    assert!(
        sdk.join("nx_pch.h.stamp").is_file(),
        "PCH stamp must be recorded"
    );
}

#[test]
fn no_change_rerun_keeps_the_validated_executable() {
    let _guard = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let fx = fixture("nochange");
    fx.assert_ok(&fx.run());
    let before = fx.exe_bytes();
    let after = fx.run();
    fx.assert_ok(&after);
    assert!(
        combined(&after).contains("the boot exe is already there"),
        "an unchanged link must reuse the validated exe:\n{}",
        combined(&after)
    );
    assert_eq!(before, fx.exe_bytes(), "the exe must not be relinked");
}

#[test]
fn touching_funcs_h_without_new_bytes_rebuilds_only_the_pch() {
    let _guard = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let fx = fixture("touch");
    fx.assert_ok(&fx.run());
    let obj = fx.latest_obj();
    let pch = obj.join("sdk/nx_pch.h.pch");
    let pch_before = mtime_seconds(&pch);
    let mut untouched_objects = Vec::new();
    for module in MODULES {
        if module == "sdk" {
            continue;
        }
        let object = obj.join(module).join(format!("module_{module}.o"));
        untouched_objects.push((object.clone(), mtime_seconds(&object)));
    }

    // Same bytes, newer mtime. Two shards are touched so the PCH (>= 2 shards) is still in play.
    touch(&fx.root.join("build/lift/sdk/funcs.h"));
    touch(&fx.root.join("build/lift/sdk/c_0000.cpp"));
    touch(&fx.root.join("build/lift/sdk/c_0001.cpp"));
    fx.set_manifest_link("stale-touch-test");
    // `touch` has one-second resolution; make the PCH clearly older than the touched header.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    touch(&fx.root.join("build/lift/sdk/funcs.h"));

    let output = fx.run();
    fx.assert_ok(&output);
    let text = combined(&output);
    assert!(
        text.contains("compiling 2 of 9"),
        "only the two touched shards may recompile:\n{text}"
    );
    assert!(
        mtime_seconds(&pch) > pch_before,
        "the PCH must be rebuilt after the mtime-only touch"
    );
    for (object, mtime) in untouched_objects {
        assert_eq!(
            mtime_seconds(&object),
            mtime,
            "an unrelated module object was rebuilt: {}",
            object.display()
        );
    }
}

#[test]
fn changing_funcs_h_rebuilds_the_module_and_its_objects() {
    let _guard = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let fx = fixture("changed");
    fx.assert_ok(&fx.run());
    let obj = fx.latest_obj();
    let mut untouched_objects = Vec::new();
    for module in MODULES {
        if module == "sdk" {
            continue;
        }
        let object = obj.join(module).join(format!("module_{module}.o"));
        untouched_objects.push((object.clone(), mtime_seconds(&object)));
    }
    let funcs = fx.root.join("build/lift/sdk/funcs.h");
    let mut text = fs::read_to_string(&funcs).unwrap();
    text.push_str("// declarations changed\n");
    write(&funcs, &text);
    fx.set_manifest_link("stale-content-test");

    let output = fx.run();
    fx.assert_ok(&output);
    let log = combined(&output);
    assert!(
        log.contains("compiling 3 of 9"),
        "the module source and both shards must rebuild:\n{log}"
    );
    for (object, mtime) in untouched_objects {
        assert_eq!(
            mtime_seconds(&object),
            mtime,
            "an unrelated module object was rebuilt: {}",
            object.display()
        );
    }
    assert!(fx.contains_marker("patched-sdk"));
}

#[test]
fn a_changed_lift_selects_a_new_object_directory_and_executable() {
    let _guard = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let fx = fixture("lift");
    fx.assert_ok(&fx.run());
    let first = fx.latest_obj();
    let first_link = fx.manifest_link();
    assert!(fx.contains_marker("patched-sdk"));

    // An IPS install/remove/update changes the patched ExeFS hash, which upstream records in the
    // manifest's `lift` entry. Simulate the re-lift that follows: a new lift hash and new code.
    let path = fx.root.join("build/install-manifest.json");
    let mut manifest: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["lift"] = json!({
        "tool": "fixture-tool-v2",
        "modules": { "sdk": "module-sdk-v2" },
    });
    write(&path, &serde_json::to_string_pretty(&manifest).unwrap());
    write(
        &fx.root.join("build/lift/sdk/module_sdk.cpp"),
        "#include <nxrecomp/cxx.h>\n#include \"funcs.h\"\nextern \"C\" __declspec(dllexport) const char xc2_marker_sdk[] = \"patched-sdk-v2\";\n",
    );

    let output = fx.run();
    fx.assert_ok(&output);
    let second = fx.latest_obj();
    assert_ne!(first, second, "a new lift must use a new object directory");
    assert!(fx.contains_marker("patched-sdk-v2"));
    assert_ne!(fx.manifest_link(), first_link);
}

#[test]
fn a_stale_pch_is_rebuilt_once_and_the_compile_retried() {
    let _guard = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let fx = fixture("retry");
    fx.assert_ok(&fx.run());
    let obj = fx.latest_obj();
    let module = fx.root.join("build/lift/sdk");
    let pch_dir = obj.join("sdk");
    let pch = pch_dir.join("nx_pch.h.pch");
    let header = pch_dir.join("nx_pch.h");

    // Rebuild the PCH with the old command, which records funcs.h's mtime inside the PCH.
    fs::remove_file(&pch).unwrap();
    let _ = fs::remove_file(pch_dir.join("nx_pch.h.stamp"));
    let include = fx.root.join("app/third_party/nxrecomp/recomp/include");
    let output = Command::new(&fx.zig)
        .args([
            "c++",
            "-target",
            "x86_64-windows-gnu",
            "-mcpu=x86_64+cx16+fma",
            "-std=c++20",
            "-O1",
            "-w",
            "-fno-exceptions",
            "-fno-rtti",
            "-fno-strict-aliasing",
            "-ffp-contract=off",
            "-fno-math-errno",
            "-fno-threadsafe-statics",
            "-DNX_INLINE_INDIRECT",
        ])
        .arg(format!("-I{}", include.display()))
        .arg(format!("-I{}", module.display()))
        .arg("-x")
        .arg("c++-header")
        .arg(&header)
        .arg("-o")
        .arg(&pch)
        .env("ZIG_GLOBAL_CACHE_DIR", fx.root.join("zig-global-cache"))
        .env("ZIG_LOCAL_CACHE_DIR", fx.root.join("zig-local-cache"))
        .current_dir(fx.root.join("app"))
        .output()
        .expect("build the old-style PCH");
    assert!(
        output.status.success(),
        "old-style PCH build failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let recorded = mtime_seconds(&module.join("funcs.h"));
    let pch_mtime = mtime_seconds(&pch);

    // New bytes with a mtime newer than what the PCH recorded, but older than the PCH file (the
    // exact shape Zig's content-addressed cache produces).
    let mut funcs = fs::read_to_string(module.join("funcs.h")).unwrap();
    funcs.push_str("// stale-pch\n");
    write(&module.join("funcs.h"), &funcs);
    set_mtime_seconds(&module.join("funcs.h"), recorded + 1);
    set_mtime_seconds(&pch, pch_mtime + 30);
    // Make the adapter's stamp agree with the files on disk; only clang's recorded mtime is old.
    fx.forge_pch_stamp("sdk");
    touch(&module.join("c_0000.cpp"));
    touch(&module.join("c_0001.cpp"));
    fx.set_manifest_link("stale-pch-test");

    let output = fx.run();
    fx.assert_ok(&output);
    let log = combined(&output);
    assert!(
        log.contains("stale PCH detected for sdk") && log.contains("retrying once"),
        "the stale-PCH error must trigger the bounded retry:\n{log}"
    );
    assert_eq!(
        log.matches("stale PCH detected").count(),
        1,
        "there must be exactly one retry:\n{log}"
    );
    assert!(fx.root.join("xc2_boot.exe").is_file());
}

#[test]
fn the_manifest_link_is_the_patched_lifts_full_hash() {
    let _guard = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let fx = fixture("hash");
    fx.assert_ok(&fx.run());
    let expected = fx.expected_link();
    assert_eq!(expected.len(), 64, "link_inputs_hash is a SHA-256");
    assert_eq!(fx.manifest_link(), expected);
    assert!(
        fx.manifest().get("link").and_then(Value::as_str).is_some(),
        "link must stay a complete string, never an object"
    );
    for module in MODULES {
        assert!(fx.contains_marker(&format!("patched-{module}")));
    }
}
