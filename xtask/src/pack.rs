//! 模块打包：组装 → 反向断言 → 16 KB 检查 → SHA-256 → zip

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use crate::fs_walk;

const TARGET: &str = "aarch64-linux-android";
const BIN_NAME: &str = "hyperpower";

/// 生成 SHA-256 清单时排除的文件
///
/// - `checksum.sha256`：清单自身
/// - `customize.sh` / `verify.sh`：安装期脚本，KernelSU 执行后即删除，
///   记入清单会让设备端校验**永久误报**
const CHECKSUM_EXCLUDE: &[&str] = &["checksum.sha256", "customize.sh", "verify.sh"];

/// 打包
pub fn pack(release: bool) -> Result<()> {
    let root = repo_root()?;
    let src = root.join("module").join("src");
    let dist = root.join("dist");
    let variant = if release { "release" } else { "debug" };

    let bin = root
        .join("native")
        .join("target")
        .join(TARGET)
        .join(variant)
        .join(BIN_NAME);
    if !bin.exists() {
        anyhow::bail!("未找到二进制: {}（请先 cargo xtask build）", bin.display());
    }

    println!("==> 组装模块目录");
    let stage = dist.join("stage");
    if stage.exists() {
        fs::remove_dir_all(&stage)?;
    }
    copy_tree(&src, &stage)?;

    // 放入二进制
    let bin_dir = stage.join("bin");
    fs::create_dir_all(&bin_dir)?;
    fs::copy(&bin, bin_dir.join(BIN_NAME))?;
    println!(
        "    bin/{BIN_NAME} ({:.1} KB)",
        fs::metadata(&bin)?.len() as f64 / 1024.0
    );

    // ---------- 反向断言：不得含 APK 或构建 / Git 元数据 ----------
    println!("==> 反向断言");
    assert_no_forbidden_artifacts(&stage)?;
    // ---------- 正向断言：必须有完整 WebUI（R14 / H-09）----------
    //
    // `pack` 不构建 WebUI；它只复制 `module/src/**`，随后检查已构建的
    // webroot 是否含有 index、启动脚本、两条 KernelSU 样式引用和 JS 资源。
    // `module/src/webroot/` 是 gitignored，漏跑 `webui` 时必须在这里硬失败。
    assert_webroot_present(&stage)?;

    // ---------- 16 KB 对齐检查（发布硬门槛）----------
    if release {
        println!("==> 16 KB 对齐检查");
        check_alignment(&bin_dir.join(BIN_NAME))?;
    }

    // ---------- SHA-256 清单 ----------
    println!("==> 生成 checksum.sha256");
    let count = write_checksums(&stage)?;
    println!("    {count} 项");

    // ---------- 打 zip ----------
    //
    // 🔴 产物名必须带版本号（用户要求 2026-10-22）：
    //    Release「资源」里同时存在多个版本时，只叫 `HyperPower.zip` 无法区分。
    //    版本号取自 `module/src/module.prop`（唯一真源），不在这里另存一份。
    println!("==> 打包 zip");
    let ver = module_version(&src)?;
    let zip_path = dist.join(format!("HyperPower-v{ver}.zip"));
    if zip_path.exists() {
        fs::remove_file(&zip_path)?;
    }
    make_zip(&stage, &zip_path)?;

    let size = fs::metadata(&zip_path)?.len();
    println!();
    println!("✓ 打包完成");
    println!("  产物: {}", zip_path.display());
    println!("  大小: {:.1} KB", size as f64 / 1024.0);

    Ok(())
}

/// 从 `module/src/module.prop` 读取模块版本号
///
/// 打包产物名（`HyperPower-v<ver>.zip`）与安装脚本都依赖它。
/// 读不到或为空时**直接失败**，不用猜的版本号（R17 不猜）。
pub(crate) fn module_version(src: &Path) -> Result<String> {
    let prop = fs::read_to_string(src.join("module.prop")).context("读不到 module.prop")?;
    let ver = prop
        .lines()
        .find_map(|line| line.trim().strip_prefix("version="))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .context("module.prop 缺少 version= 或值为空")?;
    Ok(ver.to_string())
}

fn repo_root() -> Result<PathBuf> {
    let manifest = std::env::var("CARGO_MANIFEST_DIR").context("缺少 CARGO_MANIFEST_DIR")?;
    Ok(Path::new(&manifest)
        .parent()
        .context("无法定位仓库根目录")?
        .to_path_buf())
}

fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    for (rel, is_dir) in fs_walk::list_entries(src)? {
        // `.gitkeep` 仅用于让空目录（如 profiles/）进入 git，
        // 不应进入模块包 —— 设备侧只应看到真实数据文件
        if rel.file_name().and_then(|n| n.to_str()) == Some(".gitkeep") {
            continue;
        }
        let target = dst.join(&rel);
        if is_dir {
            fs::create_dir_all(&target)?;
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(src.join(&rel), &target)?;
        }
    }
    Ok(())
}

/// 正向断言：模块必须包含可启动的 WebUI 入口与资源
///
/// `pack` 不构建 webroot；此门禁检查 `cargo xtask webui` 生成的产物，防止
/// 新克隆漏跑构建、只有空壳 index、资源缺失或 CORS 属性残留。
fn count_script_tags(html: &str) -> usize {
    let lower = html.to_ascii_lowercase();
    lower
        .match_indices("<script")
        .filter(|(index, _)| {
            lower
                .as_bytes()
                .get(*index + "<script".len())
                .is_some_and(|byte| byte.is_ascii_whitespace() || *byte == b'>')
        })
        .count()
}

fn assert_webroot_present(stage: &Path) -> Result<()> {
    let root = stage.join("webroot");
    let index = root.join("index.html");

    if !index.is_file() {
        anyhow::bail!(
            "缺少 webroot/index.html —— 包内没有 WebUI。\n\
             请先运行 `cargo xtask webui` 再打包（顺序：webui → pack）。"
        );
    }

    // 只有 index.html 而 assets 里没有 JS ⇒ 页面必然白屏（脚本 404）
    let assets = root.join("assets");
    let has_js = assets.is_dir()
        && fs::read_dir(&assets)
            .map(|rd| {
                rd.filter_map(Result::ok)
                    .any(|e| e.path().extension().is_some_and(|x| x == "js"))
            })
            .unwrap_or(false);
    if !has_js {
        anyhow::bail!(
            "webroot/assets 下没有 JS 产物 —— WebUI build 不完整（会白屏）。\n\
             请重新运行 `cargo xtask webui`。"
        );
    }

    let html = fs::read_to_string(&index)
        .with_context(|| format!("读取 WebUI 入口失败：{}", index.display()))?;
    if count_script_tags(&html) == 0 {
        anyhow::bail!("webroot/index.html 没有 script 标签 —— WebUI 不会启动。");
    }
    for stylesheet in ["internal/colors.css", "internal/insets.css"] {
        if !html.contains(stylesheet) {
            anyhow::bail!("webroot/index.html 缺少 KernelSU 样式引用：{stylesheet}");
        }
    }

    // `crossorigin` 会让 KernelSU WebView 因缺 CORS 头而加载失败（真机白屏事故）
    if html.to_ascii_lowercase().contains("crossorigin") {
        anyhow::bail!(
            "webroot/index.html 残留 `crossorigin` —— KernelSU WebView 不返回 \
             CORS 头，会导致内容区空白。请检查 WebUI 构建门禁（剥离步骤）。"
        );
    }

    println!(
        "    ✓ webroot 完整（index.html + script + assets JS + internal CSS，无 crossorigin）"
    );
    Ok(())
}

/// 反向断言：模块不得包含 APK、APP 目录、构建依赖/产物或 Git 元数据
fn assert_no_forbidden_artifacts(stage: &Path) -> Result<()> {
    let mut offenders: Vec<String> = Vec::new();

    for (rel, is_dir) in fs_walk::list_entries(stage)? {
        let name = rel
            .file_name()
            .map(|n| n.to_string_lossy().to_lowercase())
            .unwrap_or_default();

        if !is_dir && name.ends_with(".apk") {
            offenders.push(format!("APK: {}", rel.display()));
        }
        if is_dir && name == "app" {
            offenders.push(format!("目录 app/: {}", rel.display()));
        }
        for component in rel.components() {
            let component = component.as_os_str().to_string_lossy();
            let forbidden = if component.eq_ignore_ascii_case("node_modules") {
                Some("node_modules")
            } else if component.eq_ignore_ascii_case("target") {
                Some("target")
            } else if component.eq_ignore_ascii_case(".git") {
                Some(".git")
            } else {
                None
            };
            if let Some(name) = forbidden {
                offenders.push(format!("禁止内容 {name}: {}", rel.display()));
                break;
            }
        }
    }

    if !offenders.is_empty() {
        for offender in &offenders {
            eprintln!("    ✗ {offender}");
        }
        anyhow::bail!("模块内出现禁止内容（APK / app / node_modules / target / .git），打包中止");
    }

    println!("    ✓ 无 APK、app、node_modules、target 或 .git 元数据");
    Ok(())
}

/// 检查 ELF 的 LOAD 段是否按 16 KB 对齐
///
/// # 为什么"找不到工具"不再算通过（2026-11-20）
///
/// 旧实现：`llvm-readelf` 不可用 ⇒ 打一行提示、`return Ok(())`。
/// 后果是**本地 `cargo xtask pack` 全绿，却可能打出一个 4 KB 对齐的二进制**
/// （Android 15+ 直接加载失败）—— 只有 CI 兜底。
///
/// 现在按 [`readelf_candidates`] 逐个尝试；全都不可用就**失败**。
/// 本机能交叉编译出 `aarch64` 二进制就说明 NDK 在，找不到只是 PATH 没配，
/// 报错里写清修法即可（R17：不静默）。
fn check_alignment(bin: &Path) -> Result<()> {
    let mut missing: Vec<String> = Vec::new();

    for cand in readelf_candidates() {
        let label = cand.display().to_string();
        let out = std::process::Command::new(&cand)
            .args(["-lW", &bin.to_string_lossy()])
            .output();

        match out {
            // 工具能跑、能解析 ⇒ 用它的输出做断言
            Ok(o) if o.status.success() => return check_load_segments(&o.stdout, bin),
            // 工具能跑但读不了这个文件 ⇒ 真实问题，别用"换下一个工具"掩盖
            Ok(o) => anyhow::bail!(
                "{label} 读取 {} 失败（{}）：{}",
                bin.display(),
                o.status,
                String::from_utf8_lossy(&o.stderr).trim()
            ),
            // 工具不存在 ⇒ 记下来，继续找下一个
            Err(e) => missing.push(format!("{label}: {e}")),
        }
    }

    anyhow::bail!(
        "找不到可用的 ELF 读取工具（llvm-readelf / readelf）—— \
         16 KB 对齐检查**不能跳过**。\n\
         修法：把 NDK 的 bin 加进 PATH\
         （例：D:\\Android\\android-ndk-r29\\toolchains\\llvm\\prebuilt\\windows-x86_64\\bin），\
         或设 HYPERPOWER_READELF=<llvm-readelf 的绝对路径>。\n\
         诊断：{missing:?}"
    )
}

/// 候选的 ELF 读取工具（**顺序即优先级**）
///
/// | 顺序 | 来源 | 说明 |
/// |---|---|---|
/// | 1 | `HYPERPOWER_READELF` | 显式覆盖（CI / 特殊环境） |
/// | 2 | `llvm-readelf`（PATH） | 与 CI 的门禁口径一致 |
/// | 3 | `readelf`（PATH，GNU binutils） | MSYS2 / 交叉工具链常带 |
/// | 4 | NDK 自带的 `llvm-readelf` | 按 `ANDROID_NDK_HOME` / `ANDROID_NDK_ROOT` / `ANDROID_NDK` 推导 |
///
/// 第 4 条是给"PATHEXT 没配好"的 Windows 环境兜底的：能交叉编译就一定有 NDK。
fn readelf_candidates() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = Vec::new();
    if let Some(explicit) = std::env::var_os("HYPERPOWER_READELF") {
        v.push(PathBuf::from(explicit));
    }
    v.push(PathBuf::from("llvm-readelf"));
    v.push(PathBuf::from("readelf"));

    let host = if cfg!(windows) {
        "windows-x86_64"
    } else if cfg!(target_os = "macos") {
        "darwin-x86_64"
    } else {
        "linux-x86_64"
    };
    let exe = if cfg!(windows) {
        "llvm-readelf.exe"
    } else {
        "llvm-readelf"
    };
    for key in ["ANDROID_NDK_HOME", "ANDROID_NDK_ROOT", "ANDROID_NDK"] {
        if let Some(root) = std::env::var_os(key) {
            v.push(
                PathBuf::from(root)
                    .join("toolchains/llvm/prebuilt")
                    .join(host)
                    .join("bin")
                    .join(exe),
            );
        }
    }
    v
}

/// 解析 `readelf -lW` 的输出，断言所有 LOAD 段都是 `0x4000`（16 KB）对齐
fn check_load_segments(stdout: &[u8], bin: &Path) -> Result<()> {
    let text = String::from_utf8_lossy(stdout);
    let loads: Vec<&str> = text
        .lines()
        .filter(|l| l.trim_start().starts_with("LOAD"))
        .collect();

    if loads.is_empty() {
        anyhow::bail!("未能从 {} 中读取 LOAD 段", bin.display());
    }

    let mut bad = Vec::new();
    for l in &loads {
        let align = l.split_whitespace().last().unwrap_or("");
        if align != "0x4000" {
            bad.push(((*l).to_string(), align.to_string()));
        }
    }

    if !bad.is_empty() {
        for (l, a) in &bad {
            eprintln!("    ✗ 对齐 {a}: {l}");
        }
        anyhow::bail!("存在未按 16 KB 对齐的 LOAD 段 —— 禁止发布");
    }

    println!("    ✓ 全部 LOAD 段对齐 0x4000（16 KB）");
    Ok(())
}

/// 写入 SHA-256 清单，返回条目数
///
/// ⚠️ 清单中的路径必须是**相对模块根**的路径（设备端 `sha256sum -c` 在
/// 模块目录内执行），绝不能写入打包机的绝对路径。
fn write_checksums(stage: &Path) -> Result<usize> {
    let mut entries: Vec<(String, String)> = Vec::new();

    for rel in fs_walk::list_files(stage)? {
        let name = rel
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        if CHECKSUM_EXCLUDE.contains(&name.as_str()) {
            continue;
        }

        let data = fs::read(stage.join(&rel))?;
        let mut hasher = Sha256::new();
        hasher.update(&data);
        let hash = hex::encode(hasher.finalize());

        // 路径统一用 / 分隔（设备端为 Unix）
        let rel_unix = rel.to_string_lossy().replace('\\', "/");
        entries.push((hash, rel_unix));
    }

    entries.sort_by(|a, b| a.1.cmp(&b.1));

    let mut out = String::new();
    for (hash, path) in &entries {
        out.push_str(hash);
        out.push_str("  ");
        out.push_str(path);
        out.push('\n');
    }

    fs::write(stage.join("checksum.sha256"), out)?;
    Ok(entries.len())
}

/// 打包为 zip（内容位于 zip 根）
///
/// ⚠️ **必须显式写 Unix 权限**：zip 默认不给执行位，KernelSU 解包后
/// `bin/hyperpower` 与 `*.sh` 会变成 0644，表现为「模块装上但开不了机 /
/// `Permission denied`」。真机与 CI 都踩不到，因为本地测试不解包。
fn make_zip(stage: &Path, zip_path: &Path) -> Result<()> {
    let file = fs::File::create(zip_path)?;
    let mut zip = zip::ZipWriter::new(file);

    for (rel, is_dir) in fs_walk::list_entries(stage)? {
        let name = rel.to_string_lossy().replace('\\', "/");
        let mode = zip_unix_mode(&rel, is_dir);
        let options: zip::write::FileOptions<'_, ()> = zip::write::FileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .unix_permissions(mode);

        if is_dir {
            zip.add_directory(format!("{name}/"), options)?;
        } else {
            zip.start_file(name, options)?;
            let data = fs::read(stage.join(&rel))?;
            zip.write_all(&data)?;
        }
    }

    zip.finish()?;
    Ok(())
}

/// 打包进 zip 时使用的 Unix 权限位
///
/// | 类别 | 权限 | 理由 |
/// |---|---|---|
/// | 目录 | 0755 | 需要可进入 |
/// | `bin/*`、`*.sh` | 0755 | 必须可执行（`ctl`/`daemon`/安装脚本） |
/// | 其余文件 | 0644 | 数据/静态资源 |
fn zip_unix_mode(rel: &Path, is_dir: bool) -> u32 {
    if is_dir {
        return 0o755;
    }
    let in_bin = rel
        .components()
        .next()
        .is_some_and(|c| c.as_os_str() == "bin");
    let is_shell = rel
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("sh"));
    if in_bin || is_shell {
        0o755
    } else {
        0o644
    }
}

#[cfg(test)]
mod tests {
    use super::{assert_no_forbidden_artifacts, assert_webroot_present, count_script_tags};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT_ID: AtomicU64 = AtomicU64::new(0);
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("hyperpower-pack-test-{}-{id}", std::process::id()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const VALID_INDEX: &str = concat!(
        "<!doctype html><html><head>",
        "<link rel=\"stylesheet\" href=\"https://mui.kernelsu.org/internal/colors.css\">",
        "<link rel=\"stylesheet\" href=\"https://mui.kernelsu.org/internal/insets.css\">",
        "</head><body><script type=\"module\" src=\"./assets/main.js\"></script></body></html>"
    );

    fn write_webroot(stage: &Path, html: &str) {
        let assets = stage.join("webroot/assets");
        fs::create_dir_all(&assets).expect("create assets dir");
        fs::write(assets.join("main.js"), "export {};\n").expect("write JS asset");
        fs::write(stage.join("webroot/index.html"), html).expect("write index");
    }

    #[test]
    fn script_count_requires_a_real_script_tag() {
        assert_eq!(
            count_script_tags("<SCRIPT type=module></SCRIPT><scripture></scripture>"),
            1
        );
        assert_eq!(count_script_tags("<scripture></scripture>"), 0);
    }

    #[test]
    fn webroot_requires_script_and_both_kernelsu_stylesheets() {
        let stage = TempDir::new();
        write_webroot(stage.path(), VALID_INDEX);
        assert!(assert_webroot_present(stage.path()).is_ok());

        for (missing, html) in [
            (
                "script",
                VALID_INDEX.replace("<script type=", "<scripture type="),
            ),
            (
                "internal/colors.css",
                VALID_INDEX.replace("internal/colors.css", "colors.css"),
            ),
            (
                "internal/insets.css",
                VALID_INDEX.replace("internal/insets.css", "insets.css"),
            ),
            (
                "crossorigin",
                VALID_INDEX.replace(
                    "type=\"module\"",
                    "type=\"module\" crossorigin=\"anonymous\"",
                ),
            ),
        ] {
            let case = TempDir::new();
            write_webroot(case.path(), &html);
            let error = assert_webroot_present(case.path()).unwrap_err().to_string();
            assert!(
                error.contains(missing),
                "expected {missing:?}, got {error:?}"
            );
        }
    }

    #[test]
    fn pack_rejects_apks_and_embedded_build_or_git_trees() {
        for forbidden in [
            "nested/package/node_modules/pkg/index.js",
            "native/target/debug/hyperpower",
            ".git/config",
        ] {
            let stage = TempDir::new();
            let path = stage.path().join(forbidden);
            fs::create_dir_all(path.parent().expect("parent")).expect("create tree");
            fs::write(&path, "fixture").expect("write fixture");
            assert!(
                assert_no_forbidden_artifacts(stage.path()).is_err(),
                "expected {forbidden} to be rejected"
            );
        }

        let apk_stage = TempDir::new();
        fs::write(apk_stage.path().join("bundle.APK"), "fixture").expect("write APK");
        assert!(assert_no_forbidden_artifacts(apk_stage.path()).is_err());
    }

    #[test]
    fn pack_allows_names_that_only_contain_forbidden_tokens() {
        let stage = TempDir::new();
        let file = stage
            .path()
            .join("assets/targeting/node_modules-not/keep.apk.txt");
        fs::create_dir_all(file.parent().expect("parent")).expect("create tree");
        fs::write(&file, "fixture").expect("write fixture");
        assert!(assert_no_forbidden_artifacts(stage.path()).is_ok());
    }

    /// zip 必须显式写入执行位，否则解包后 `bin/hyperpower` 是 0644
    #[test]
    fn zip_writes_executable_mode_for_binaries_and_scripts() {
        use super::{make_zip, zip_unix_mode};

        assert_eq!(zip_unix_mode(Path::new("bin"), true), 0o755);
        assert_eq!(zip_unix_mode(Path::new("bin/hyperpower"), false), 0o755);
        assert_eq!(zip_unix_mode(Path::new("service.sh"), false), 0o755);
        assert_eq!(zip_unix_mode(Path::new("defaults/config.json"), false), 0o644);
        assert_eq!(zip_unix_mode(Path::new("webroot/index.html"), false), 0o644);

        let stage = TempDir::new();
        fs::create_dir_all(stage.path().join("bin")).expect("create bin");
        fs::write(stage.path().join("bin/hyperpower"), "fixture").expect("write bin");
        fs::create_dir_all(stage.path().join("webroot")).expect("create webroot");
        fs::write(stage.path().join("webroot/index.html"), "fixture").expect("write html");
        let zip_path = stage.path().join("out.zip");
        make_zip(stage.path(), &zip_path).expect("make zip");

        let file = fs::File::open(&zip_path).expect("open zip");
        let mut archive = zip::ZipArchive::new(file).expect("read zip");
        for index in 0..archive.len() {
            let entry = archive.by_index(index).expect("entry");
            let mode = entry
                .unix_mode()
                .expect("zip 条目必须带 Unix 权限") & 0o777;
            let name = entry.name();
            let expected = if entry.is_dir() || name == "bin/hyperpower" {
                0o755
            } else {
                0o644
            };
            assert_eq!(mode, expected, "{name} 权限错误");
        }
    }
}
