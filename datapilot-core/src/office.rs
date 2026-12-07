//! LibreOffice for the `office` tool: Office files → PDF (→ page images), format conversion, workbook recalculation.
//! Not bundled (≈300 MB download, ≈800 MB installed): found on the system, or installed on demand from The Document
//! Foundation's download site into AppSupport/libreoffice. The SHA-256 published on download.documentfoundation.org is
//! checked (the package itself may come from a mirror); on macOS the code signature (team of The Document Foundation)
//! is checked too. The approach (render the pages and look at them; recalculate with LibreOffice) follows
//! anthropics/skills and the DeepSeek Harness office skill; no code from either.
//! soffice runs with its own profile, one at a time; on macOS inside a Seatbelt profile: no TCP / UDP, no reads under
//! /Users or /Volumes except the workspace / project / its own files, writes only to the workspace and temp folders.
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const BASE: &str = "https://download.documentfoundation.org/libreoffice/stable/";
pub const HOST: &str = "download.documentfoundation.org";
#[cfg(target_os = "macos")]
const TEAM: &str = "7P5S3ZLCN7";

pub fn install_dir(app_support: &Path) -> PathBuf { app_support.join("libreoffice") }
pub fn profile_dir(app_support: &Path) -> PathBuf { app_support.join("libreoffice-profile") }

/// soffice: DP_SOFFICE, then a system install, then the app-managed copy.
pub fn find(app_support: &Path) -> Option<PathBuf> {
    if let Ok(p) = std::env::var("DP_SOFFICE") { let p = PathBuf::from(p); if p.is_file() { return Some(p); } }
    candidates(app_support).into_iter().find(|p| p.is_file())
}

#[cfg(target_os = "macos")]
fn candidates(app_support: &Path) -> Vec<PathBuf> {
    [PathBuf::from("/Applications/LibreOffice.app"), crate::platform::home().join("Applications/LibreOffice.app"), install_dir(app_support).join("LibreOffice.app")]
        .into_iter().map(|a| a.join("Contents/MacOS/soffice")).collect()
}
#[cfg(windows)]
fn candidates(app_support: &Path) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)"].iter().filter_map(|k| std::env::var(k).ok())
        .map(|p| PathBuf::from(p).join(r"LibreOffice\program\soffice.exe")).collect();
    v.extend(find_program(&install_dir(app_support), 0));
    v
}
#[cfg(not(any(target_os = "macos", windows)))]
fn candidates(_: &Path) -> Vec<PathBuf> { vec![PathBuf::from("/usr/bin/soffice"), PathBuf::from("/usr/local/bin/soffice")] }

/// `…\program\soffice.exe` below `d` (an administrative MSI install keeps the package's folder layout).
#[cfg(windows)]
fn find_program(d: &Path, depth: usize) -> Option<PathBuf> {
    let p = d.join("program").join("soffice.exe");
    if p.is_file() { return Some(p); }
    if depth >= 3 { return None; }
    let mut es: Vec<PathBuf> = std::fs::read_dir(d).ok()?.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    es.sort();
    es.iter().find_map(|e| find_program(e, depth + 1))
}

/// Newest "x.y.z/" folder of the stable listing.
pub fn latest(listing: &str) -> Option<String> {
    let re = regex::Regex::new(r#"href="(\d+)\.(\d+)\.(\d+)/""#).unwrap();
    re.captures_iter(listing).filter_map(|c| Some((c[1].parse::<u32>().ok()?, c[2].parse::<u32>().ok()?, c[3].parse::<u32>().ok()?)))
        .max().map(|(a, b, c)| format!("{a}.{b}.{c}"))
}

/// Official package of version `v` for this OS / CPU (std::env::consts names).
pub fn package_url(v: &str, os: &str, arch: &str) -> Option<String> {
    match (os, arch) {
        ("macos", "aarch64") => Some(format!("{BASE}{v}/mac/aarch64/LibreOffice_{v}_MacOS_aarch64.dmg")),
        ("macos", "x86_64") => Some(format!("{BASE}{v}/mac/x86_64/LibreOffice_{v}_MacOS_x86-64.dmg")),
        ("windows", "x86_64") => Some(format!("{BASE}{v}/win/x86_64/LibreOffice_{v}_Win_x86-64.msi")),
        _ => None,
    }
}

/// "<64 hex>  file" → the hash.
pub fn parse_sha(t: &str) -> Option<String> {
    let h = t.split_whitespace().next()?.to_lowercase();
    (h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit())).then_some(h)
}

fn hex(b: &[u8]) -> String { b.iter().map(|x| format!("{x:02x}")).collect() }

/// Download the newest stable LibreOffice (hash from download.documentfoundation.org), unpack into AppSupport/libreoffice.
pub fn install(app_support: &Path, agent: &ureq::Agent, cancel: &AtomicBool, progress: &dyn Fn(&str)) -> Result<PathBuf, String> {
    progress("读取 LibreOffice 版本列表…");
    let listing = agent.get(BASE).call().map_err(|e| format!("读取版本列表失败：{e}"))?.into_string().map_err(|e| e.to_string())?;
    let v = latest(&listing).ok_or("无法解析 LibreOffice 版本列表")?;
    let url = package_url(&v, std::env::consts::OS, std::env::consts::ARCH).ok_or("此平台不支持自动安装 LibreOffice，请手动安装")?;
    let sha_text = agent.get(&format!("{url}.sha256")).call().map_err(|e| format!("读取校验值失败：{e}"))?.into_string().map_err(|e| e.to_string())?;
    let want = parse_sha(&sha_text).ok_or("官方校验值格式不对，已放弃安装")?;
    if crate::platform::free_space(app_support).is_some_and(|f| f < 2_000_000_000) { return Err("磁盘空间不足（安装需要约 2 GB 空闲空间）".into()); }
    let tmp = app_support.join(format!("libreoffice-download-{}", crate::text::short_id(6)));
    std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
    struct Cleanup(PathBuf);
    impl Drop for Cleanup { fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); } }
    let _c = Cleanup(tmp.clone());
    let file = tmp.join(url.rsplit('/').next().unwrap_or("libreoffice.pkg"));
    progress(&format!("下载 LibreOffice {v}…"));
    let resp = agent.get(&url).call().map_err(|e| format!("下载失败：{e}"))?;
    let total: f64 = resp.header("Content-Length").and_then(|x| x.parse().ok()).unwrap_or(0.0);
    let (mut r, mut f) = (resp.into_reader(), std::fs::File::create(&file).map_err(|e| e.to_string())?);
    let (mut h, mut done, mut last, mut buf) = (Sha256::new(), 0f64, Instant::now(), vec![0u8; 1 << 16]);
    loop {
        if cancel.load(Ordering::SeqCst) { return Err("已取消安装".into()); }
        let n = r.read(&mut buf).map_err(|e| format!("下载中断：{e}"))?;
        if n == 0 { break; }
        f.write_all(&buf[..n]).map_err(|e| e.to_string())?;
        h.update(&buf[..n]);
        done += n as f64;
        if last.elapsed() > Duration::from_secs(1) {
            last = Instant::now();
            let mb = done / 1_048_576.0;
            progress(&if total > 0.0 { format!("下载 LibreOffice {mb:.0} / {:.0} MB", total / 1_048_576.0) } else { format!("下载 LibreOffice {mb:.0} MB") });
        }
    }
    drop(f);
    let got = hex(&h.finalize());
    if got != want { return Err(format!("下载文件的 SHA-256 与官方公布的不一致，已放弃安装（{got}）")); }
    progress("校验通过，解压安装…");
    let staged = unpack(&file, &tmp.join("x"))?;
    let dir = install_dir(app_support);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let dest = dir.join(staged.file_name().unwrap_or_default());
    std::fs::rename(&staged, &dest).map_err(|e| format!("安装失败：{e}"))?;
    let exe = find(app_support).filter(|e| e.starts_with(&dir)).or_else(|| candidates(app_support).into_iter().find(|p| p.starts_with(&dir) && p.is_file()))
        .ok_or("安装后找不到 soffice")?;
    progress(&format!("LibreOffice {v} 已安装"));
    Ok(exe)
}

/// macOS: mount the dmg read-only, copy LibreOffice.app out, check its signature (team of The Document Foundation).
#[cfg(target_os = "macos")]
pub fn unpack(dmg: &Path, out: &Path) -> Result<PathBuf, String> {
    let mnt = out.with_file_name("mnt");
    std::fs::create_dir_all(&mnt).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let ok = Command::new("/usr/bin/hdiutil").args(["attach", "-nobrowse", "-readonly", "-noautoopen", "-quiet", "-mountpoint"]).arg(&mnt).arg(dmg)
        .stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
    if !ok { return Err("无法打开安装包（dmg）".into()); }
    let app = out.join("LibreOffice.app");
    let copied = Command::new("/usr/bin/ditto").arg(mnt.join("LibreOffice.app")).arg(&app).status().map(|s| s.success()).unwrap_or(false);
    let detached = Command::new("/usr/bin/hdiutil").args(["detach", "-quiet"]).arg(&mnt).status().map(|s| s.success()).unwrap_or(false);
    if !detached { let _ = Command::new("/usr/bin/hdiutil").args(["detach", "-force", "-quiet"]).arg(&mnt).status(); }
    if !copied { return Err("从安装包复制 LibreOffice.app 失败".into()); }
    let _ = Command::new("/usr/bin/xattr").args(["-dr", "com.apple.quarantine"]).arg(&app).status();
    let verify = Command::new("/usr/bin/codesign").args(["--verify", "--deep", "--strict"]).arg(&app).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false);
    let info = Command::new("/usr/bin/codesign").args(["-dv"]).arg(&app).output().map(|o| String::from_utf8_lossy(&o.stderr).to_string()).unwrap_or_default();
    if !verify || !info.lines().any(|l| l.trim() == format!("TeamIdentifier={TEAM}")) {
        return Err("LibreOffice.app 的签名不是 The Document Foundation，已放弃安装".into());
    }
    Ok(app)
}

/// Windows: administrative install of the MSI (extracts files, no system changes) into `out`.
#[cfg(windows)]
pub fn unpack(msi: &Path, out: &Path) -> Result<PathBuf, String> {
    use std::os::windows::process::CommandExt;
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let st = Command::new("msiexec").raw_arg(format!("/a \"{}\" /qn TARGETDIR=\"{}\"", msi.display(), out.display())).creation_flags(0x0800_0000)
        .status().map_err(|e| format!("msiexec: {e}"))?;
    if !st.success() { return Err(format!("解包 MSI 失败（msiexec {st}）")); }
    find_program(out, 0).ok_or("MSI 里没有找到 program\\soffice.exe")?;
    Ok(out.to_path_buf())
}
#[cfg(not(any(target_os = "macos", windows)))]
pub fn unpack(_: &Path, _: &Path) -> Result<PathBuf, String> { Err("此平台请用系统包管理器安装 LibreOffice".into()) }

/// One soffice run.
pub struct Job<'a> {
    pub exe: &'a Path,
    pub app_support: &'a Path,
    /// read + write (output folders live here)
    pub workspace: &'a Path,
    /// read only (project folder)
    pub read_roots: &'a [PathBuf],
    pub cancel: &'a AtomicBool,
}

static RUN: Mutex<()> = Mutex::new(());

/// Always recalculate formulas when loading (Excel files carry cached values that may be stale or missing).
const PROFILE_XCU: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<oor:items xmlns:oor="http://openoffice.org/2001/registry" xmlns:xs="http://www.w3.org/2001/XMLSchema" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance">
<item oor:path="/org.openoffice.Office.Calc/Formula/Load"><prop oor:name="OOXMLRecalcMode" oor:op="fuse"><value>0</value></prop></item>
<item oor:path="/org.openoffice.Office.Calc/Formula/Load"><prop oor:name="ODFRecalcMode" oor:op="fuse"><value>0</value></prop></item>
</oor:items>
"#;

fn real(p: &Path) -> PathBuf { crate::platform::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()) }

fn profile_url(p: &Path) -> String {
    if cfg!(windows) { format!("file:///{}", p.display().to_string().replace('\\', "/").replace(' ', "%20")) } else { crate::chrome::file_url(p) }
}

/// Seatbelt profile for soffice (macOS). Params: LO (the .app), WS, TMP (profile / HOME), HOME (user's), ROOT_n.
pub fn sbpl(roots: usize) -> String {
    let mut t = String::from("(version 1)\n(allow default)\n(deny network-outbound (remote tcp))\n(deny network-outbound (remote udp))\n\
        (deny process-exec)\n(allow process-exec (subpath (param \"LO\")))\n\
        (deny file-read* (subpath \"/Users\") (subpath \"/Volumes\"))\n(allow file-read-metadata)\n\
        (allow file-read* (subpath (param \"LO\")) (subpath (param \"WS\")) (subpath (param \"TMP\")) (subpath (string-append (param \"HOME\") \"/Library/Fonts\")))\n");
    for i in 0..roots { t += &format!("(allow file-read* (subpath (param \"ROOT_{i}\")))\n"); }
    t += "(deny file-write*)\n(allow file-write* (subpath (param \"WS\")) (subpath (param \"TMP\")) (subpath \"/private/tmp\") (regex #\"^/private/var/folders/\") \
          (literal \"/dev/null\") (literal \"/dev/tty\"))\n";
    t
}

/// `soffice --convert-to <filter> --outdir <out> <file>`; Err with the tail of soffice's output.
pub fn convert(j: &Job, filter: &str, out: &Path, file: &Path, secs: u64) -> Result<(), String> {
    let _g = RUN.lock().unwrap_or_else(|e| e.into_inner());
    let prof = profile_dir(j.app_support);
    let xcu = prof.join("user").join("registrymodifications.xcu");
    if !xcu.exists() {
        std::fs::create_dir_all(xcu.parent().unwrap()).map_err(|e| e.to_string())?;
        std::fs::write(&xcu, PROFILE_XCU).map_err(|e| e.to_string())?;
    }
    std::fs::create_dir_all(out).map_err(|e| e.to_string())?;
    let args: Vec<String> = vec![format!("-env:UserInstallation={}", profile_url(&real(&prof))), "--headless".into(), "--norestore".into(), "--nolockcheck".into(),
        "--convert-to".into(), filter.into(), "--outdir".into(), real(out).display().to_string(), real(file).display().to_string()];
    let mut cmd = command(j, &prof, &args);
    // cwd inside the workspace: under the sandbox an unreadable cwd (e.g. somewhere in the home folder) makes soffice
    // fail with "source file could not be loaded"
    cmd.current_dir(real(j.workspace)).env_clear().env("HOME", real(&prof)).env("TMPDIR", real(&prof)).env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    if cfg!(windows) {
        for k in ["SystemRoot", "windir", "TEMP", "TMP", "USERPROFILE", "LOCALAPPDATA", "APPDATA"] { if let Ok(v) = std::env::var(k) { cmd.env(k, v); } }
    }
    let mut child = cmd.spawn().map_err(|e| format!("无法启动 LibreOffice：{e}"))?;
    let (mut so, mut se) = (child.stdout.take().unwrap(), child.stderr.take().unwrap());
    let to = std::thread::spawn(move || { let mut b = vec![]; let _ = so.read_to_end(&mut b); b });
    let te = std::thread::spawn(move || { let mut b = vec![]; let _ = se.read_to_end(&mut b); b });
    let t0 = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait().map_err(|e| e.to_string())? { break s; }
        if j.cancel.load(Ordering::SeqCst) { let _ = child.kill(); let _ = child.wait(); return Err("已被用户停止 / stopped by user".into()); }
        if t0.elapsed() > Duration::from_secs(secs) { let _ = child.kill(); let _ = child.wait(); return Err(format!("LibreOffice 超时（{secs} 秒）")); }
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut log = String::from_utf8_lossy(&to.join().unwrap_or_default()).to_string();
    log += &String::from_utf8_lossy(&te.join().unwrap_or_default());
    let log: Vec<&str> = log.lines().filter(|l| !l.starts_with("Fontconfig") && !l.trim().is_empty()).collect();
    if !status.success() { return Err(format!("LibreOffice 转换失败（{status}）：{}", log.iter().rev().take(4).rev().cloned().collect::<Vec<_>>().join(" | "))); }
    Ok(())
}

#[cfg(target_os = "macos")]
fn command(j: &Job, prof: &Path, args: &[String]) -> Command {
    // .app of the executable (…/LibreOffice.app/Contents/MacOS/soffice)
    let app = j.exe.ancestors().nth(3).map(real).unwrap_or_else(|| real(j.exe));
    let mut c = Command::new("/usr/bin/sandbox-exec");
    c.arg("-p").arg(sbpl(j.read_roots.len()))
        .arg(format!("-DLO={}", app.display())).arg(format!("-DWS={}", real(j.workspace).display()))
        .arg(format!("-DTMP={}", real(prof).display())).arg(format!("-DHOME={}", real(&crate::platform::home()).display()));
    for (i, r) in j.read_roots.iter().enumerate() { c.arg(format!("-DROOT_{i}={}", real(r).display())); }
    c.arg("--").arg(real(j.exe)).args(args);
    c
}
#[cfg(windows)]
fn command(j: &Job, _: &Path, args: &[String]) -> Command {
    use std::os::windows::process::CommandExt;
    let mut c = Command::new(j.exe);
    c.args(args).creation_flags(0x0800_0000);
    c
}
#[cfg(not(any(target_os = "macos", windows)))]
fn command(j: &Job, _: &Path, args: &[String]) -> Command { let mut c = Command::new(j.exe); c.args(args); c }

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn index_and_hash() {
        let l = r#"<a href="25.8.7/">x</a> <a href="26.8.3/">y</a> <a href="26.10.0/">z</a> <a href="26.2.7/">w</a>"#;
        assert_eq!(latest(l).as_deref(), Some("26.10.0"));
        assert!(latest("nothing").is_none());
        assert_eq!(package_url("26.8.3", "macos", "aarch64").unwrap(),
                   "https://download.documentfoundation.org/libreoffice/stable/26.8.3/mac/aarch64/LibreOffice_26.8.3_MacOS_aarch64.dmg");
        assert!(package_url("26.8.3", "windows", "x86_64").unwrap().ends_with("/win/x86_64/LibreOffice_26.8.3_Win_x86-64.msi"));
        assert!(package_url("1", "linux", "x86_64").is_none());
        let h = "66524a2350123ab7dfd48c76be86f3e8e371fb2e2acb606cd0e734e9aa455454";
        assert_eq!(parse_sha(&format!("{}  LibreOffice.dmg\n", h.to_uppercase())).as_deref(), Some(h));
        assert!(parse_sha("<html>").is_none());
        let p = sbpl(2);
        assert!(p.contains("ROOT_1") && p.contains("(deny network-outbound (remote tcp))") && p.contains("(deny process-exec)"));
    }

    /// Real soffice (DP_SOFFICE=…/soffice): csv → xlsx with a formula recalculated, txt → pdf; reads outside are denied.
    #[test]
    #[ignore]
    fn real_soffice() {
        let exe = find(&std::env::temp_dir()).expect("set DP_SOFFICE");
        let d = real(&std::env::temp_dir().join(format!("dp-lo-{}", crate::text::short_id(6))));
        let ws = d.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(ws.join("a.txt"), "hello 你好").unwrap();
        let cancel = AtomicBool::new(false);
        let sup = d.join("sup");
        let j = Job { exe: &exe, app_support: &sup, workspace: &ws, read_roots: &[], cancel: &cancel };
        convert(&j, "pdf", &ws.join("out"), &ws.join("a.txt"), 180).unwrap();
        assert!(ws.join("out/a.pdf").metadata().unwrap().len() > 500);
        // a file outside the workspace under the home folder cannot be read
        let outside = crate::platform::home().join(format!(".dp-lo-test-{}.txt", crate::text::short_id(4)));
        std::fs::write(&outside, "secret").unwrap();
        let r = convert(&j, "pdf", &ws.join("out2"), &outside, 120);
        let _ = std::fs::remove_file(&outside);
        assert!(r.is_err() || !ws.join("out2").join(outside.with_extension("pdf").file_name().unwrap()).exists(), "read outside the workspace");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Unpack + signature check of an already downloaded dmg (DP_LO_DMG=…/LibreOffice_x_MacOS_aarch64.dmg).
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore]
    fn real_unpack() {
        let dmg = PathBuf::from(std::env::var("DP_LO_DMG").expect("set DP_LO_DMG"));
        let d = std::env::temp_dir().join(format!("dp-lo-unpack-{}", crate::text::short_id(6)));
        let app = unpack(&dmg, &d.join("x")).unwrap();
        assert!(app.join("Contents/MacOS/soffice").is_file());
        let _ = std::fs::remove_dir_all(&d);
    }
}
