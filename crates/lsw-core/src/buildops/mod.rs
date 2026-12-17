use std::fs;
use std::path::{Path, PathBuf};

use lsw_config::{ResolvedToolchain, TargetArch};

use crate::envops::{self, Environment};
use crate::error::{Error, Result};
use crate::project::Project;

/// Aot operations.
pub mod aot;
mod lockfile;
mod toolchain;

pub(crate) use lockfile::check_lock;
pub(crate) use toolchain::effective_toolchain;

use lockfile::{stamp_build_dir, sync_lockfile};
use toolchain::{run_step, run_step_with_env, write_meson_cross_file};

const MAX_DIR_ENTRIES: usize = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Build System.
pub enum BuildSystem {
    /// Cmake.
    Cmake,
    /// Cargo.
    Cargo,
    /// Make.
    Make,
    /// Ninja.
    Ninja,
    /// Meson.
    Meson,
    /// Zig.
    Zig,
    /// Dotnet.
    Dotnet,
    /// Explicit.
    Explicit,
}

impl BuildSystem {
    /// Label.
    pub fn label(self) -> &'static str {
        match self {
            BuildSystem::Cmake => "CMake",
            BuildSystem::Cargo => "Cargo",
            BuildSystem::Make => "Make",
            BuildSystem::Ninja => "Ninja",
            BuildSystem::Meson => "Meson",
            BuildSystem::Zig => "Zig",
            BuildSystem::Dotnet => ".NET",
            BuildSystem::Explicit => "explicit",
        }
    }
}

fn check_case_sensitivity(project: &Project) -> Result<()> {
    let hazards = crate::caseops::hazards(&project.root);
    if hazards.is_empty() {
        return Ok(());
    }
    let detail = hazards
        .iter()
        .map(|h| format!("  {}: {}", h.dir, h.names.join(", ")))
        .collect::<Vec<_>>()
        .join("\n");
    if project.manifest.filesystem.case == lsw_config::CaseSensitivity::Strict {
        return Err(Error::CaseCollision { detail });
    }
    for h in &hazards {
        tracing::warn!(
            dir = %h.dir,
            names = %h.names.join(", "),
            "case-insensitive filename collision: these clash on Windows"
        );
    }
    Ok(())
}

pub(crate) fn detect_build_system(root: &Path) -> Option<BuildSystem> {
    if root.join("CMakeLists.txt").is_file() {
        Some(BuildSystem::Cmake)
    } else if root.join("meson.build").is_file() {
        Some(BuildSystem::Meson)
    } else if root.join("build.zig").is_file() {
        Some(BuildSystem::Zig)
    } else if root.join("Cargo.toml").is_file() {
        Some(BuildSystem::Cargo)
    } else if crate::dotnetops::has_dotnet_project(root) {
        Some(BuildSystem::Dotnet)
    } else if root.join("build.ninja").is_file() {
        Some(BuildSystem::Ninja)
    } else if root.join("Makefile").is_file() || root.join("makefile").is_file() {
        Some(BuildSystem::Make)
    } else {
        None
    }
}

fn build_system_from_name(name: &str) -> Option<BuildSystem> {
    match name {
        "cmake" => Some(BuildSystem::Cmake),
        "cargo" => Some(BuildSystem::Cargo),
        "make" => Some(BuildSystem::Make),
        "ninja" => Some(BuildSystem::Ninja),
        "meson" => Some(BuildSystem::Meson),
        "zig" => Some(BuildSystem::Zig),
        "dotnet" => Some(BuildSystem::Dotnet),
        _ => None,
    }
}

pub(crate) fn zig_target(arch: TargetArch) -> Option<&'static str> {
    match arch {
        TargetArch::X86_64 => Some("x86_64-windows-gnu"),
        TargetArch::X86 => Some("x86-windows-gnu"),
        TargetArch::Aarch64 => Some("aarch64-windows-gnu"),
        TargetArch::Armv7 => Some("arm-windows-gnu"),
        TargetArch::Arm64Ec => None,
    }
}

#[derive(Debug, Default)]
/// Build Options.
pub struct BuildOptions {
    /// System.
    pub system: Option<String>,
    /// Update lock.
    pub update_lock: bool,
    /// Reproducible.
    pub reproducible: bool,
    /// Aot.
    pub aot: bool,
    /// Coverage.
    pub coverage: bool,
}

#[derive(Debug)]
/// Build Report.
pub struct BuildReport {
    /// System.
    pub system: BuildSystem,
    /// Commands.
    pub commands: Vec<String>,
    /// Artifacts.
    pub artifacts: Vec<PathBuf>,
    /// Lock written.
    pub lock_written: bool,
}

/// Build.
pub fn build(project: &Project, env: &Environment, opts: &BuildOptions) -> Result<BuildReport> {
    check_case_sensitivity(project)?;
    envops::link_project(env, project)?;
    let lock_written = sync_lockfile(project, env, opts.update_lock)?;
    stamp_build_dir(project, env)?;

    let explicit = project.manifest.build.as_ref();
    let system = match (opts.system.as_deref(), explicit) {
        (Some("explicit") | None, Some(_)) => BuildSystem::Explicit,
        (Some(name), _) => {
            build_system_from_name(name).ok_or_else(|| Error::UnknownBuildSystem {
                name: name.to_owned(),
            })?
        }
        (None, None) => detect_build_system(&project.root).ok_or(Error::NoBuildSystem)?,
    };

    let mut tc = effective_toolchain(env, project);
    if opts.reproducible {
        tc.link_flags.push("-Wl,--no-insert-timestamp".to_owned());
    }
    if opts.coverage {
        for flags in [&mut tc.c_flags, &mut tc.link_flags] {
            flags.push("-fprofile-instr-generate".to_owned());
            flags.push("-fcoverage-mapping".to_owned());
        }
    }
    if matches!(
        system,
        BuildSystem::Cmake
            | BuildSystem::Meson
            | BuildSystem::Make
            | BuildSystem::Ninja
            | BuildSystem::Explicit
    ) && let Some(obj) = crate::resourceops::embed_object(project, env, &tc)?
    {
        tc.link_flags.push(obj.display().to_string());
    }
    let mut commands = Vec::new();
    let flat_layout = matches!(
        system,
        BuildSystem::Make | BuildSystem::Ninja | BuildSystem::Explicit
    );
    let pre_build = if flat_layout {
        artifact_fingerprints(&project.root)
    } else {
        std::collections::HashMap::new()
    };
    let artifact_dir = match system {
        BuildSystem::Explicit => {
            let spec = explicit.ok_or(Error::NoBuildSystem)?;
            run_step(project, env, &tc, &spec.command, &mut commands)?;
            project.root.clone()
        }
        BuildSystem::Cargo => build_cargo(project, env, &tc, &mut commands)?,
        BuildSystem::Cmake => build_cmake(project, env, &tc, &mut commands)?,
        BuildSystem::Make => {
            run_step(project, env, &tc, &["make".to_owned()], &mut commands)?;
            project.root.clone()
        }
        BuildSystem::Ninja => {
            run_step(project, env, &tc, &["ninja".to_owned()], &mut commands)?;
            project.root.clone()
        }
        BuildSystem::Zig => build_zig(project, env, &tc, &mut commands)?,
        BuildSystem::Dotnet => build_dotnet(project, env, &tc, opts, &mut commands)?,
        BuildSystem::Meson => build_meson(project, env, &tc, &mut commands)?,
    };

    let mut artifacts = find_artifacts(&artifact_dir, &project.root);
    if flat_layout {
        artifacts = reconcile_flat_artifacts(project, artifacts, &pre_build)?;
    }
    verify_artifacts_are_pe(project, &artifacts)?;

    if opts.reproducible {
        let canon_root = project.root.canonicalize().ok();
        for artifact in &artifacts {
            let abs = project.root.join(artifact);
            let within = canon_root
                .as_ref()
                .zip(abs.canonicalize().ok())
                .is_some_and(|(root, canon)| canon.starts_with(root));
            if within {
                lsw_pe::set_coff_timestamp(&abs, 0)?;
            }
        }
    }

    let deployed = deploy_runtime_dlls(&tc, &artifacts, &project.root)?;
    if !deployed.is_empty() {
        artifacts.extend(deployed);
        artifacts.sort();
        artifacts.dedup();
    }

    Ok(BuildReport {
        system,
        commands,
        artifacts,
        lock_written,
    })
}

fn build_cargo(
    project: &Project,
    env: &Environment,
    tc: &ResolvedToolchain,
    commands: &mut Vec<String>,
) -> Result<PathBuf> {
    let triple =
        env.manifest
            .target_arch
            .rust_gnu_triple()
            .ok_or_else(|| Error::RustTargetUnavailable {
                arch: env.manifest.target_arch.to_string(),
            })?;
    crate::rustops::ensure_target(env.manifest.target_arch)?;
    let default_linker = format!("{}-gcc", env.manifest.target_arch.mingw_triple());
    let cargo_env = if which(&default_linker).is_some() {
        Vec::new()
    } else {
        let triple_env = triple.to_uppercase().replace('-', "_");
        let link_args: String = tc
            .c_flags
            .iter()
            .chain(&tc.link_flags)
            .map(|f| format!("-Clink-arg={f}"))
            .collect::<Vec<_>>()
            .join(" ");
        vec![
            (
                format!("CARGO_TARGET_{triple_env}_LINKER"),
                tc.cc.display().to_string(),
            ),
            (format!("CARGO_TARGET_{triple_env}_RUSTFLAGS"), link_args),
        ]
    };
    run_step_with_env(
        project,
        env,
        tc,
        &[
            "cargo".to_owned(),
            "build".to_owned(),
            "--target".to_owned(),
            triple.to_owned(),
        ],
        &cargo_env,
        commands,
    )?;
    Ok(project.root.join("target").join(triple).join("debug"))
}

fn build_cmake(
    project: &Project,
    env: &Environment,
    tc: &ResolvedToolchain,
    commands: &mut Vec<String>,
) -> Result<PathBuf> {
    let toolchain_file = env.layout.cmake_toolchain_file();
    lsw_toolchain::write_cmake_toolchain_file(&toolchain_file, tc, env.manifest.target_arch)
        .map_err(|e| Error::io(toolchain_file.clone(), e))?;

    let generator = if which("ninja").is_some() {
        Some("Ninja")
    } else {
        None
    };
    let toolchain_contents =
        read_capped_string(&toolchain_file, 4 * 1024 * 1024).unwrap_or_default();
    let cmake_config = format!(
        "{tc:?}|arch={}|generator={generator:?}|toolchain_path={}|toolchain_body={}|prefix={}|emulator={}|deps={:?}|env={}",
        env.manifest.target_arch,
        toolchain_file.display(),
        toolchain_contents,
        env.layout.prefix().display(),
        env.manifest.runtime.executable.display(),
        crate::depsops::dep_dirs(project, env.manifest.target_arch),
        ambient_env_fingerprint()
    );
    refresh_stale_cmake_build_dir(&project.root.join("build"), &cmake_config)?;
    crate::resourceops::embed_object(project, env, tc)?;
    let mut configure = vec![
        "cmake".to_owned(),
        "-S".to_owned(),
        ".".to_owned(),
        "-B".to_owned(),
        "build".to_owned(),
        format!("-DCMAKE_TOOLCHAIN_FILE={}", toolchain_file.display()),
        "-DCMAKE_BUILD_TYPE=Debug".to_owned(),
        format!(
            "-DCMAKE_CROSSCOMPILING_EMULATOR={}",
            env.manifest.runtime.executable.display()
        ),
    ];
    if let Some(g) = generator {
        configure.push("-G".to_owned());
        configure.push(g.to_owned());
    }
    if project.manifest.toolchain.ccache {
        if which("ccache").is_some() {
            configure.push("-DCMAKE_C_COMPILER_LAUNCHER=ccache".to_owned());
            configure.push("-DCMAKE_CXX_COMPILER_LAUNCHER=ccache".to_owned());
        } else {
            tracing::warn!(
                "[toolchain] ccache = true but ccache is not installed; building without it"
            );
        }
    }
    run_step(project, env, tc, &configure, commands)?;
    run_step(
        project,
        env,
        tc,
        &["cmake".to_owned(), "--build".to_owned(), "build".to_owned()],
        commands,
    )?;
    write_cmake_toolchain_marker(&project.root.join("build"), &cmake_config)?;
    Ok(project.root.join("build"))
}

fn build_zig(
    project: &Project,
    env: &Environment,
    tc: &ResolvedToolchain,
    commands: &mut Vec<String>,
) -> Result<PathBuf> {
    let target =
        zig_target(env.manifest.target_arch).ok_or_else(|| Error::RustTargetUnavailable {
            arch: env.manifest.target_arch.to_string(),
        })?;
    run_step(
        project,
        env,
        tc,
        &[
            "zig".to_owned(),
            "build".to_owned(),
            format!("-Dtarget={target}"),
        ],
        commands,
    )?;
    Ok(project.root.join("zig-out"))
}

fn build_dotnet(
    project: &Project,
    env: &Environment,
    tc: &ResolvedToolchain,
    opts: &BuildOptions,
    commands: &mut Vec<String>,
) -> Result<PathBuf> {
    let rid = crate::dotnetops::dotnet_rid(env.manifest.target_arch).ok_or_else(|| {
        Error::RustTargetUnavailable {
            arch: env.manifest.target_arch.to_string(),
        }
    })?;
    let mut args = vec![
        "dotnet".to_owned(),
        "publish".to_owned(),
        "-c".to_owned(),
        "Debug".to_owned(),
        "-r".to_owned(),
        rid.to_owned(),
        "--self-contained".to_owned(),
        "true".to_owned(),
    ];
    if opts.aot || project.manifest.toolchain.aot {
        let setup = aot::prepare(project, env, tc)?;
        args.extend(aot::publish_args(&setup));
    }
    let publish_dir = project.root.join("bin").join("lsw-publish");
    args.push("-o".to_owned());
    args.push(publish_dir.display().to_string());
    run_step(project, env, tc, &args, commands)?;
    Ok(publish_dir)
}

fn build_meson(
    project: &Project,
    env: &Environment,
    tc: &ResolvedToolchain,
    commands: &mut Vec<String>,
) -> Result<PathBuf> {
    let cross_file = env.layout.root.join("meson-cross.ini");
    write_meson_cross_file(&cross_file, tc, env.manifest.target_arch)
        .map_err(|e| Error::io(cross_file.clone(), e))?;
    let (mc, mcxx, mlink) = toolchain::effective_flags(project, env, tc);
    let cross_hash = lsw_toolchain::sha256_file(&cross_file)
        .ok()
        .map(|h| format!("{h}\n{mc}\n{mcxx}\n{mlink}"));
    let configured = project.root.join("build").join("meson-info").is_dir();
    let fp_path = project.root.join("build").join(".lsw-meson-cross");
    let recorded_fp = read_capped_string(&fp_path, 1024 * 1024);
    let fp_match = configured && recorded_fp.as_deref() == cross_hash.as_deref();
    if !fp_match {
        let mut setup = vec![
            "meson".to_owned(),
            "setup".to_owned(),
            "build".to_owned(),
            format!("--cross-file={}", cross_file.display()),
        ];
        if configured {
            setup.push("--reconfigure".to_owned());
        }
        run_step(project, env, tc, &setup, commands)?;
        if let Some(hash) = &cross_hash {
            safe_marker_write(&fp_path, hash)?;
        }
    }
    run_step(
        project,
        env,
        tc,
        &[
            "meson".to_owned(),
            "compile".to_owned(),
            "-C".to_owned(),
            "build".to_owned(),
        ],
        commands,
    )?;
    Ok(project.root.join("build"))
}

fn reconcile_flat_artifacts(
    project: &Project,
    mut artifacts: Vec<PathBuf>,
    pre_build: &std::collections::HashMap<PathBuf, (u64, std::time::SystemTime)>,
) -> Result<Vec<PathBuf>> {
    let manifest = project.root.join("build").join(".lsw-artifacts");
    artifacts.retain(|rel| is_safe_artifact(rel));
    let touched: Vec<PathBuf> = artifacts
        .iter()
        .filter(|rel| {
            let abs = project.root.join(rel);
            match (file_fingerprint(&abs), pre_build.get(abs.as_path())) {
                (Some(now), Some(before)) => now != *before,
                (Some(_), None) => true,
                _ => false,
            }
        })
        .cloned()
        .collect();
    if !touched.is_empty() {
        artifacts = touched;
        if let Err(e) = safe_marker_write(&manifest, encode_artifact_manifest(&artifacts)) {
            tracing::warn!("could not write artifact manifest: {e}");
        }
    } else if let Some(recorded) = read_capped(&manifest, 4 * 1024 * 1024) {
        let remembered: Vec<PathBuf> = decode_artifact_manifest(&recorded)
            .into_iter()
            .filter(|rel| is_safe_artifact(rel) && project.root.join(rel).is_file())
            .collect();
        if !remembered.is_empty() {
            artifacts = remembered;
        }
    }
    Ok(artifacts)
}

fn verify_artifacts_are_pe(project: &Project, artifacts: &[PathBuf]) -> Result<()> {
    for artifact in artifacts {
        let absolute = project.root.join(artifact);
        match lsw_pe::detect(&absolute)? {
            lsw_pe::BinaryKind::Pe(_) => {}
            other => {
                return Err(Error::ArtifactNotPe {
                    artifact: artifact.clone(),
                    found: format!("{other:?}"),
                });
            }
        }
    }
    Ok(())
}

fn ambient_env_fingerprint() -> String {
    use sha2::Digest;
    use std::os::unix::ffi::OsStrExt;
    let mut vars: Vec<(std::ffi::OsString, std::ffi::OsString)> = std::env::vars_os().collect();
    vars.sort();
    let mut hasher = sha2::Sha256::new();
    for (k, v) in vars {
        hasher.update(k.as_bytes());
        hasher.update(b"=");
        hasher.update(v.as_bytes());
        hasher.update(b"\0");
    }
    format!("{:x}", hasher.finalize())
}

fn cmake_config_fingerprint(config: &str) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(config.as_bytes()))
}

fn refresh_stale_cmake_build_dir(build_dir: &Path, config: &str) -> Result<()> {
    if !build_dir.join("CMakeCache.txt").is_file() {
        return Ok(());
    }
    let fingerprint = cmake_config_fingerprint(config);
    let marker = build_dir.join(".lsw-toolchain");
    let recorded = read_capped_string(&marker, 1024 * 1024);
    if recorded.is_some_and(|m| m.trim() == fingerprint) {
        return Ok(());
    }
    fs::remove_dir_all(build_dir).map_err(|e| Error::io(build_dir.to_path_buf(), e))?;
    fs::create_dir_all(build_dir).map_err(|e| Error::io(build_dir.to_path_buf(), e))?;
    fs::write(&marker, fingerprint).map_err(|e| Error::io(marker.clone(), e))?;
    Ok(())
}

fn write_cmake_toolchain_marker(build_dir: &Path, config: &str) -> Result<()> {
    fs::create_dir_all(build_dir).map_err(|e| Error::io(build_dir.to_path_buf(), e))?;
    safe_marker_write(
        &build_dir.join(".lsw-toolchain"),
        cmake_config_fingerprint(config),
    )
}

fn is_safe_artifact(rel: &Path) -> bool {
    !rel.is_absolute()
        && !rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
}

fn encode_artifact_manifest(artifacts: &[PathBuf]) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    let mut out = Vec::new();
    for p in artifacts {
        out.extend_from_slice(p.as_os_str().as_bytes());
        out.push(0);
    }
    out
}

fn decode_artifact_manifest(bytes: &[u8]) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let sep = if bytes.contains(&0) { 0u8 } else { b'\n' };
    bytes
        .split(|b| *b == sep)
        .filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(std::ffi::OsStr::from_bytes(s)))
        .collect()
}

pub(crate) fn read_capped(path: &Path, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let file = fs::File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(max).read_to_end(&mut buf).ok()?;
    Some(buf)
}

pub(crate) fn read_capped_string(path: &Path, max: u64) -> Option<String> {
    String::from_utf8(read_capped(path, max)?).ok()
}

pub(super) fn safe_marker_write(path: &Path, contents: impl AsRef<[u8]>) -> Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        fs::remove_file(path).map_err(|e| Error::io(path.to_path_buf(), e))?;
    }
    fs::write(path, contents).map_err(|e| Error::io(path.to_path_buf(), e))
}

fn file_fingerprint(path: &Path) -> Option<(u64, std::time::SystemTime)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

fn artifact_fingerprints(
    root: &Path,
) -> std::collections::HashMap<PathBuf, (u64, std::time::SystemTime)> {
    let mut out = std::collections::HashMap::new();
    let mut paths = Vec::new();
    walk(root, &mut paths);
    for p in paths {
        if let Some(fp) = file_fingerprint(&p) {
            out.insert(p, fp);
        }
    }
    out
}

fn find_artifacts(build_dir: &std::path::Path, project_root: &std::path::Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk(build_dir, &mut out);
    out.sort();
    out.into_iter()
        .map(|p| p.strip_prefix(project_root).map(PathBuf::from).unwrap_or(p))
        .collect()
}

fn walk(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    const MAX_DEPTH: usize = 64;
    const MAX_ARTIFACTS: usize = 100_000;
    let mut dir_budget: usize = 1_000_000;
    walk_depth(dir, out, MAX_DEPTH, MAX_ARTIFACTS, &mut dir_budget);
}

fn walk_depth(
    dir: &std::path::Path,
    out: &mut Vec<PathBuf>,
    depth: usize,
    max: usize,
    dir_budget: &mut usize,
) {
    if depth == 0 || out.len() >= max || *dir_budget == 0 {
        return;
    }
    *dir_budget -= 1;
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten().take(MAX_DIR_ENTRIES) {
        if out.len() >= max {
            return;
        }
        let path = entry.path();
        let Ok(ftype) = entry.file_type() else {
            continue;
        };
        if ftype.is_symlink() {
            continue;
        }
        if ftype.is_dir() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            let cargo_internal = (name == "deps" || name == "build") && dir.join("deps").is_dir();
            if name == "CMakeFiles" || cargo_internal {
                continue;
            }
            walk_depth(&path, out, depth - 1, max, dir_budget);
        } else if ftype.is_file()
            && path
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("exe") || e.eq_ignore_ascii_case("dll"))
        {
            out.push(path);
        }
    }
}

pub(crate) fn which(program: &str) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(program))
        .find(|c| {
            c.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

fn deploy_runtime_dlls(
    tc: &ResolvedToolchain,
    artifacts: &[PathBuf],
    project_root: &Path,
) -> Result<Vec<PathBuf>> {
    let sysroot_bin = tc.sysroot.join("bin");
    if !sysroot_bin.is_dir() {
        return Ok(Vec::new());
    }
    let mut available: std::collections::BTreeMap<String, PathBuf> =
        std::collections::BTreeMap::new();
    for entry in fs::read_dir(&sysroot_bin)
        .map_err(|e| Error::io(sysroot_bin.clone(), e))?
        .flatten()
        .take(MAX_DIR_ENTRIES)
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.to_ascii_lowercase().ends_with(".dll") {
            available.insert(name.to_ascii_lowercase(), entry.path());
        }
    }
    if available.is_empty() {
        return Ok(Vec::new());
    }

    let mut deployed = Vec::new();
    let mut done: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
    let canon_root = project_root.canonicalize().ok();
    for artifact in artifacts {
        let abs = project_root.join(artifact);
        let Some(dir) = abs.parent().map(Path::to_path_buf) else {
            continue;
        };
        let within = canon_root
            .as_ref()
            .zip(dir.canonicalize().ok())
            .is_some_and(|(root, canon)| canon.starts_with(root));
        if !within {
            continue;
        }
        let mut work = vec![abs.clone()];
        while let Some(pe) = work.pop() {
            let Ok(imports) = lsw_pe::imports(&pe) else {
                continue;
            };
            for import in imports {
                let Some(src) = available.get(&import.to_ascii_lowercase()) else {
                    continue;
                };
                let target = dir.join(src.file_name().expect("dll has a file name"));
                if !done.insert(target.clone()) {
                    continue;
                }
                if fs::symlink_metadata(&target).is_err() {
                    fs::copy(src, &target).map_err(|e| Error::io(target.clone(), e))?;
                }
                if let Ok(rel) = target.strip_prefix(project_root) {
                    deployed.push(rel.to_path_buf());
                }
                work.push(target);
            }
        }
    }
    Ok(deployed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buildops::toolchain::api_defines;
    use lsw_config::LinkMode;
    use std::process::Command;

    #[test]
    fn which_finds_sh() {
        assert!(which("sh").is_some());
        assert!(which("definitely-not-a-real-tool-xyz").is_none());
    }

    #[test]
    fn artifact_manifest_roundtrips_including_newline_names() {
        let items = vec![
            PathBuf::from("app.exe"),
            PathBuf::from("build/sub/tool.dll"),
            PathBuf::from("weird\nname.exe"),
        ];
        let encoded = encode_artifact_manifest(&items);
        assert!(encoded.contains(&0));
        assert_eq!(decode_artifact_manifest(&encoded), items);
    }

    #[test]
    fn artifact_manifest_decodes_legacy_newline_format() {
        let legacy = b"app.exe\nsecond.exe\n";
        assert_eq!(
            decode_artifact_manifest(legacy),
            vec![PathBuf::from("app.exe"), PathBuf::from("second.exe")]
        );
        assert_eq!(decode_artifact_manifest(b""), [] as [std::path::PathBuf; 0]);
    }

    #[test]
    fn artifacts_walk_skips_cmakefiles() {
        let tmp = tempfile::tempdir().unwrap();
        let build = tmp.path().join("build");
        fs::create_dir_all(build.join("CMakeFiles/x")).unwrap();
        fs::write(build.join("app.exe"), b"MZ").unwrap();
        fs::write(build.join("CMakeFiles/x/probe.exe"), b"MZ").unwrap();
        fs::write(build.join("notes.txt"), b"x").unwrap();
        let found = find_artifacts(&build, tmp.path());
        assert_eq!(found, vec![PathBuf::from("build/app.exe")]);
    }

    fn tc_with(link_flags: Vec<String>, sysroot: PathBuf) -> ResolvedToolchain {
        ResolvedToolchain {
            provider: "mingw-gcc".into(),
            version: "test".into(),
            cc: PathBuf::from("/usr/bin/x86_64-w64-mingw32-gcc"),
            cxx: PathBuf::from("/usr/bin/x86_64-w64-mingw32-g++"),
            sysroot,
            c_flags: vec![],
            cxx_flags: vec![],
            link_flags,
        }
    }

    #[test]
    fn build_system_detection_prefers_in_a_stable_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(detect_build_system(root), None);
        std::fs::write(root.join("Makefile"), "all:\n").unwrap();
        assert_eq!(detect_build_system(root), Some(BuildSystem::Make));
        std::fs::write(root.join("meson.build"), "project('x')\n").unwrap();
        assert_eq!(detect_build_system(root), Some(BuildSystem::Meson));
        std::fs::write(root.join("CMakeLists.txt"), "").unwrap();
        assert_eq!(detect_build_system(root), Some(BuildSystem::Cmake));
        assert_eq!(build_system_from_name("ninja"), Some(BuildSystem::Ninja));
        assert_eq!(build_system_from_name("bogus"), None);
    }

    #[test]
    fn api_defines_map_known_versions_and_ignore_unknown() {
        assert_eq!(
            api_defines("win10"),
            vec![
                "-D_WIN32_WINNT=0x0A00",
                "-DWINVER=0x0A00",
                "-DNTDDI_VERSION=0x0A000000",
            ]
        );
        assert_eq!(api_defines("win7")[0], "-D_WIN32_WINNT=0x0601");
        assert_eq!(api_defines("nonsense"), [] as [String; 0]);
    }

    #[test]
    fn dynamic_link_strips_static_flags() {
        use lsw_config::{ProjectManifest, ProjectSection};
        let tmp = tempfile::tempdir().unwrap();
        let env = crate::envops::Environment {
            name: "e".into(),
            layout: lsw_config::EnvironmentLayout::new(tmp.path().join("env")),
            manifest: lsw_config::EnvironmentManifest {
                name: "e".into(),
                format: lsw_config::ENVIRONMENT_FORMAT_VERSION,
                target_arch: lsw_config::TargetArch::X86_64,
                toolchain: tc_with(
                    vec![
                        "-static".into(),
                        "-lwinpthread".into(),
                        "-fuse-ld=lld".into(),
                    ],
                    PathBuf::from("/usr/x86_64-w64-mingw32"),
                ),
                runtime: lsw_config::ResolvedRuntime {
                    provider: "wine".into(),
                    version: "11".into(),
                    executable: PathBuf::from("/usr/bin/wine"),
                },
            },
        };
        let mut manifest = ProjectManifest {
            project: ProjectSection { name: "p".into() },
            ..Default::default()
        };
        let project = Project {
            root: tmp.path().to_path_buf(),
            manifest: {
                manifest.toolchain.link = LinkMode::Dynamic;
                manifest
            },
        };
        let eff = effective_toolchain(&env, &project);
        assert!(!eff.link_flags.iter().any(|f| f == "-static"));
        assert!(!eff.link_flags.iter().any(|f| f == "-lwinpthread"));
        assert!(eff.link_flags.iter().any(|f| f == "-fuse-ld=lld"));
    }

    #[test]
    fn deploy_copies_imported_dlls_only_case_insensitive() {
        let cc = "x86_64-w64-mingw32-gcc";
        if which(cc).is_none() {
            eprintln!("skipping: {cc} not installed");
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let sysroot = tmp.path().join("sysroot");
        fs::create_dir_all(sysroot.join("bin")).unwrap();
        fs::write(sysroot.join("bin/kernel32.dll"), b"MZ not-a-real-pe").unwrap();
        fs::write(
            sysroot.join("bin/libnotimported-1.dll"),
            b"MZ not-a-real-pe",
        )
        .unwrap();

        let build = tmp.path().join("build");
        fs::create_dir_all(&build).unwrap();
        let src = tmp.path().join("t.c");
        fs::write(&src, "int main(void){return 0;}\n").unwrap();
        let ok = Command::new(cc)
            .arg(&src)
            .arg("-o")
            .arg(build.join("t.exe"))
            .status()
            .is_ok_and(|s| s.success());
        if !ok {
            eprintln!("skipping: cross compile failed");
            return;
        }

        let tc = tc_with(vec![], sysroot);
        let deployed =
            deploy_runtime_dlls(&tc, &[PathBuf::from("build/t.exe")], tmp.path()).unwrap();
        assert!(build.join("kernel32.dll").is_file());
        assert!(!build.join("libnotimported-1.dll").is_file());
        assert!(deployed.contains(&PathBuf::from("build/kernel32.dll")));
    }
}
