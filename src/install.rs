use crate::platform;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    env, fs, io,
    os::windows::fs::MetadataExt,
    path::{Path, PathBuf},
};
use windows::{
    Win32::{
        System::Com::*,
        UI::{
            Shell::*,
            WindowsAndMessaging::{IDYES, MB_ICONQUESTION, MB_YESNO},
        },
    },
    core::{GUID, HSTRING, Interface, w},
};

pub(crate) fn folder(id: &GUID) -> Result<PathBuf> {
    unsafe {
        let raw = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None)?;
        let path = raw.to_string();
        CoTaskMemFree(Some(raw.0.cast()));
        Ok(path?.into())
    }
}
pub fn base() -> Result<PathBuf> {
    Ok(folder(&FOLDERID_LocalAppData)?.join("CodexPro"))
}
const EXE: &str = "CodexPro.exe";
const MANIFEST: &str = "install.json";
const ASKED: &str = "shortcut-prompted";
const TAG: &str = "CodexPro.Usage.v1";
#[derive(Serialize, Deserialize)]
struct Record {
    owner: String,
    links: Vec<PathBuf>,
}
fn shell_link() -> Result<IShellLinkW> {
    unsafe { Ok(CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?) }
}
fn owned(link: &Path, exe: &Path) -> bool {
    fn check(link: &Path, exe: &Path) -> Result<bool> {
        unsafe {
            let item = shell_link()?;
            let doc: IPersistFile = item.cast()?;
            doc.Load(&HSTRING::from(link.as_os_str()), STGM_READ)?;
            let mut file = vec![0; 32768];
            let mut args = [0; 256];
            item.GetPath(&mut file, std::ptr::null_mut(), 0)?;
            item.GetArguments(&mut args)?;
            let decode = |a: &[u16]| {
                String::from_utf16_lossy(a.split(|c| *c == 0).next().unwrap_or_default())
            };
            Ok(decode(&file).eq_ignore_ascii_case(&exe.to_string_lossy())
                && decode(&args) == "--launch")
        }
    }
    check(link, exe).unwrap_or(false)
}
fn create_link(path: &Path, exe: &Path) -> Result<()> {
    unsafe {
        let item = shell_link()?;
        item.SetPath(&HSTRING::from(exe.as_os_str()))?;
        item.SetArguments(w!("--launch"))?;
        item.SetWorkingDirectory(&HSTRING::from(exe.parent().unwrap().as_os_str()))?;
        item.SetDescription(w!("CodexPro · 启动官方 Codex 并显示用量状态栏"))?;
        item.SetIconLocation(&HSTRING::from(exe.as_os_str()), 0)?;
        let file: IPersistFile = item.cast()?;
        file.Save(&HSTRING::from(path.as_os_str()), true)?;
    }
    Ok(())
}
fn locations() -> Result<[PathBuf; 2]> {
    Ok([folder(&FOLDERID_Desktop)?, folder(&FOLDERID_Programs)?])
}
const NAMES: [&str; 2] = ["Codex.lnk", "Codex（用量状态栏）.lnk"];

pub fn first_launch() -> Result<()> {
    first_launch_at(
        &base()?,
        || {
            platform::message(
                "是否在桌面和开始菜单创建「Codex」快捷方式？\n\n选择「是」会将 CodexPro 安装到当前用户目录。\n选择「否」会直接运行，不创建快捷方式。\n\n只询问这一次。建议直接双击启动，普通模式会开启本机调试端口。",
                MB_YESNO | MB_ICONQUESTION,
            ) == IDYES
        },
        locations,
    )
}

fn first_launch_at(
    dir: &Path,
    ask: impl FnOnce() -> bool,
    roots: impl FnOnce() -> Result<[PathBuf; 2]>,
) -> Result<()> {
    if dir.join(MANIFEST).is_file() || dir.join(ASKED).is_file() {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    ensure!(dir.symlink_metadata()?.file_attributes() & 0x400 == 0);
    // Reserve the prompt atomically so that two quick launches cannot ask twice.
    match fs::File::create_new(dir.join(ASKED)) {
        Ok(_) => (),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        Err(e) => return Err(e.into()),
    }
    if ask() {
        install_at(dir.to_owned(), roots()?)?;
    }
    Ok(())
}

pub fn install() -> Result<()> {
    install_at(base()?, locations()?)
}
fn install_at(base: PathBuf, roots: [PathBuf; 2]) -> Result<()> {
    platform::app_file()?;
    let exe = base.join(EXE);
    if base.try_exists()? {
        ensure!(base.symlink_metadata()?.file_attributes() & 0x400 == 0);
        for entry in fs::read_dir(&base)? {
            ensure!(
                entry?.file_name() == ASKED,
                "安装目录已存在其他文件，请先检查原安装目录。"
            );
        }
    }
    let mut links = vec![];
    for dir in roots {
        let p = NAMES
            .iter()
            .map(|s| dir.join(s))
            .find(|p| !p.exists())
            .context("两个快捷方式名称均被占用，请保留原入口并另行整理。")?;
        links.push(p);
    }
    fs::create_dir_all(&base)?;
    let mut output = fs::File::create_new(&exe)?;
    let mut made = vec![];
    let work = (|| -> Result<()> {
        io::copy(&mut fs::File::open(env::current_exe()?)?, &mut output)?;
        drop(output);
        for p in &links {
            ensure!(!p.exists());
            create_link(p, &exe)?;
            made.push(p.clone());
            ensure!(owned(p, &exe), "无法确认快捷方式归属。");
        }
        let record = Record {
            owner: TAG.into(),
            links,
        };
        fs::write(base.join(MANIFEST), serde_json::to_vec_pretty(&record)?)?;
        Ok(())
    })();
    if work.is_err() {
        for p in made {
            if owned(&p, &exe) {
                let _ = fs::remove_file(p);
            }
        }
        for name in [EXE, MANIFEST] {
            let _ = fs::remove_file(base.join(name));
        }
        let _ = fs::remove_dir(base);
    }
    work
}
pub fn uninstall() -> Result<()> {
    uninstall_at(base()?, locations()?)
}
fn uninstall_at(base: PathBuf, roots: [PathBuf; 2]) -> Result<()> {
    let exe = base.join(EXE);
    if !base.try_exists()? {
        return Ok(());
    }
    ensure!(base.symlink_metadata()?.file_attributes() & 0x400 == 0);
    let asked = base.join(ASKED);
    if !base.join(MANIFEST).exists() && asked.is_file() && !exe.exists() {
        fs::remove_file(asked)?;
        let _ = fs::remove_dir(base);
        return Ok(());
    }
    let record: Record = serde_json::from_slice(&fs::read(base.join(MANIFEST))?)?;
    ensure!(record.owner == TAG, "未识别安装记录。");
    let installed = exe.try_exists()?;
    if installed && env::current_exe()?.canonicalize()? == exe.canonicalize()? {
        bail!("请使用安装目录外的原始 CodexPro.exe --uninstall 卸载。")
    }
    #[cfg(not(test))]
    platform::stop_worker(true)?;
    // If the file is locked, leave the links and manifest intact for a retry.
    // A manually removed executable must not prevent shortcut cleanup.
    if installed {
        fs::remove_file(&exe)?;
    }
    for p in record.links {
        if roots
            .iter()
            .any(|dir| NAMES.iter().any(|name| dir.join(name) == p))
            && owned(&p, &exe)
        {
            fs::remove_file(p)?;
        }
    }
    fs::remove_file(base.join(MANIFEST))?;
    if asked.is_file() {
        fs::remove_file(asked)?;
    }
    let _ = fs::remove_dir(base);
    Ok(())
}

#[cfg(test)]
#[test]
fn shortcut_roundtrip() -> Result<()> {
    let _apt = platform::Com::init()?;
    let temp = env::current_dir()?
        .join("target")
        .join(format!("shell-{}", std::process::id()));
    fs::create_dir(&temp)?;
    let app = temp.join("CodexPro");
    let roots = [temp.join("桌面"), temp.join("Programs")];
    for dir in &roots {
        fs::create_dir(dir)?;
    }
    let no_prompt = || -> bool { panic!("不应重复询问创建快捷方式") };
    let dirs = || Ok(roots.clone());
    first_launch_at(&app, || false, dirs)?;
    first_launch_at(&app, no_prompt, dirs)?;
    ensure!(!app.join(EXE).exists() && roots.iter().all(|r| !r.join("Codex.lnk").exists()));
    // Opting out does not prevent explicit installation later.
    install_at(app.clone(), roots.clone())?;
    for dir in &roots {
        let shortcut = dir.join("Codex.lnk");
        ensure!(owned(&shortcut, &app.join(EXE)));
        // The Shell Link header must not request elevation (RunAsUser).
        let header = fs::read(&shortcut)?;
        let flags = u32::from_le_bytes(header[20..24].try_into()?);
        ensure!(flags & 0x2000 == 0, "快捷方式不应请求管理员权限");
    }
    uninstall_at(app.clone(), roots.clone())?;
    fs::write(roots[0].join(NAMES[0]), "original")?;
    first_launch_at(&app, || true, dirs)?;
    first_launch_at(&app, no_prompt, dirs)?;
    fs::remove_file(app.join(ASKED))?;
    first_launch_at(&app, no_prompt, dirs)?;
    ensure!(owned(&roots[0].join(NAMES[1]), &app.join(EXE)));
    unsafe {
        let link = shell_link()?;
        let doc: IPersistFile = link.cast()?;
        doc.Load(
            &HSTRING::from(roots[0].join(NAMES[1]).as_os_str()),
            STGM_READ,
        )?;
        let mut icon = [0u16; 1024];
        let mut index = -1;
        link.GetIconLocation(&mut icon, &mut index)?;
        let raw = icon.split(|c| *c == 0).next().unwrap();
        ensure!(index == 0 && Path::new(&String::from_utf16(raw)?) == app.join(EXE));
    }
    let other = roots[1].join(NAMES[0]);
    fs::remove_file(&other)?;
    create_link(&other, &env::current_exe()?)?;
    uninstall_at(app.clone(), roots.clone())?;
    ensure!(!app.exists() && !roots[0].join(NAMES[1]).exists());
    ensure!(other.exists() && fs::read_to_string(roots[0].join(NAMES[0]))? == "original");
    install_at(app.clone(), roots.clone())?;
    fs::remove_file(app.join(EXE))?;
    uninstall_at(app.clone(), roots.clone())?;
    uninstall_at(app.clone(), roots.clone())?;
    ensure!(!app.exists() && roots.iter().all(|r| !r.join(NAMES[1]).exists()));
    ensure!(other.exists() && fs::read_to_string(roots[0].join(NAMES[0]))? == "original");
    fs::remove_file(other)?;
    fs::remove_file(roots[0].join(NAMES[0]))?;
    for dir in roots {
        fs::remove_dir(dir)?;
    }
    fs::remove_dir(temp)?;
    Ok(())
}
