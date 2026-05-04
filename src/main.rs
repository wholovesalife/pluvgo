// pluvgo. fast neovim plugin manager, single rust binary.
//
// reads ~/.config/nvim/pluvgo.toml, clones plugins into the user's
// nvim data dir, writes a deterministic lockfile, generates a tiny
// lua shim that adds each plugin to runtimepath. parallel git, no
// node/python runtime in sight.
//
//   pluvgo install        clone everything in pluvgo.toml
//   pluvgo update         pull each plugin to its branch tip, refresh lock
//   pluvgo list           print installed plugins + sha
//   pluvgo lock           rewrite the lockfile from current on-disk shas
//   pluvgo init           scaffold a starter pluvgo.toml
//   pluvgo doctor         show resolved paths, nvim version, git version

#![allow(clippy::vec_init_then_push)]

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use indicatif::{ProgressBar, ProgressStyle};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

#[derive(Parser, Debug)]
#[command(name = "pluvgo", about = "fast neovim plugin manager", version)]
struct Cli {
    /// override the path to the spec file (defaults to ~/.config/nvim/pluvgo.toml)
    #[arg(long)]
    config: Option<PathBuf>,

    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// clone all plugins listed in the spec file
    Install,
    /// pull each plugin to its branch tip, refresh lockfile
    Update,
    /// print installed plugins + locked sha
    List,
    /// rewrite the lockfile from current on-disk shas
    Lock,
    /// scaffold a starter pluvgo.toml
    Init,
    /// print resolved paths, nvim version, git version
    Doctor,
    /// emit the lua shim that adds plugins to runtimepath
    Shim,
    /// verify every on-disk plugin matches the sha pinned in the lockfile.
    /// useful in CI to assert a build is reproducible without touching the
    /// network. exits 1 on the first mismatch.
    Check,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
struct Spec {
    /// where the cloned plugins live. defaults to nvim data dir.
    #[serde(default)]
    install_dir: Option<PathBuf>,
    /// where the generated lua shim is written. defaults to nvim config dir.
    #[serde(default)]
    shim_path: Option<PathBuf>,
    /// list of plugins to install.
    #[serde(default)]
    plugin: Vec<Plugin>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
struct Plugin {
    /// e.g. "nvim-treesitter/nvim-treesitter"
    repo: String,
    /// branch / tag / sha to track. defaults to the upstream default branch.
    #[serde(default)]
    rev: Option<String>,
    /// override the cloned dirname. defaults to the part after the slash in `repo`.
    #[serde(default)]
    name: Option<String>,
    /// command to run after clone/update, from inside the plugin dir.
    #[serde(default)]
    build: Option<String>,
    /// when true, plugin is added to runtimepath. defaults to true.
    #[serde(default = "default_true")]
    enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, Serialize, Clone)]
struct LockEntry {
    repo: String,
    rev: String,
    sha: String,
}

#[derive(Debug, Deserialize, Serialize, Default)]
struct Lock {
    /// keyed by plugin dirname.
    plugins: BTreeMap<String, LockEntry>,
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME not set")
}

fn nvim_config_dir() -> Result<PathBuf> {
    if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(x).join("nvim"));
    }
    Ok(home()?.join(".config").join("nvim"))
}

fn nvim_data_dir() -> Result<PathBuf> {
    if let Some(x) = std::env::var_os("XDG_DATA_HOME") {
        return Ok(PathBuf::from(x).join("nvim"));
    }
    Ok(home()?.join(".local").join("share").join("nvim"))
}

fn default_config_path() -> Result<PathBuf> {
    Ok(nvim_config_dir()?.join("pluvgo.toml"))
}

fn default_lock_path() -> Result<PathBuf> {
    Ok(nvim_config_dir()?.join("pluvgo.lock"))
}

fn default_shim_path() -> Result<PathBuf> {
    Ok(nvim_config_dir()?.join("lua").join("pluvgo_runtime.lua"))
}

fn default_install_dir() -> Result<PathBuf> {
    Ok(nvim_data_dir()?.join("pluvgo"))
}

fn read_spec(path: &Path) -> Result<Spec> {
    let s =
        fs::read_to_string(path).with_context(|| format!("reading spec at {}", path.display()))?;
    let v: Spec = toml::from_str(&s).context("parsing pluvgo.toml")?;
    Ok(v)
}

fn read_lock(path: &Path) -> Result<Lock> {
    if !path.exists() {
        return Ok(Lock::default());
    }
    let s = fs::read_to_string(path)?;
    let l: Lock = toml::from_str(&s).context("parsing pluvgo.lock")?;
    Ok(l)
}

fn write_lock(path: &Path, lock: &Lock) -> Result<()> {
    let s = toml::to_string_pretty(lock)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, s)?;
    Ok(())
}

fn plugin_dirname(p: &Plugin) -> Result<String> {
    if let Some(n) = &p.name {
        return Ok(n.clone());
    }
    let parts: Vec<&str> = p.repo.split('/').collect();
    let last = parts.last().context("invalid repo")?;
    Ok((*last).to_string())
}

fn run_git(args: &[&str], cwd: Option<&Path>) -> Result<String> {
    let mut c = Command::new("git");
    c.args(args);
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    let out = c.output().context("running git")?;
    if !out.status.success() {
        anyhow::bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn ensure_clone(install_root: &Path, plugin: &Plugin) -> Result<(String, String)> {
    let dirname = plugin_dirname(plugin)?;
    let dest = install_root.join(&dirname);
    let url = format!("https://github.com/{}.git", plugin.repo);

    if !dest.exists() {
        fs::create_dir_all(install_root)?;
        run_git(
            &[
                "clone",
                "--filter=blob:none",
                "--depth=1",
                "--no-tags",
                &url,
                dest.to_str().unwrap(),
            ],
            None,
        )?;
    }

    if let Some(rev) = &plugin.rev {
        // fetch the target ref into a remote-tracking ref, then checkout
        // detached at FETCH_HEAD. handles branches, tags, and full shas
        // uniformly.
        run_git(
            &[
                "fetch",
                "--depth=1",
                "origin",
                &format!("+{rev}:refs/pluvgo/{rev}"),
            ],
            Some(&dest),
        )
        .or_else(|_| run_git(&["fetch", "--depth=1", "origin", rev], Some(&dest)))?;
        run_git(
            &[
                "-c",
                "advice.detachedHead=false",
                "checkout",
                "--quiet",
                "FETCH_HEAD",
            ],
            Some(&dest),
        )?;
    }

    let sha = run_git(&["rev-parse", "HEAD"], Some(&dest))?;
    let rev_tracked = plugin.rev.clone().unwrap_or_else(|| String::from("HEAD"));

    if let Some(build) = &plugin.build {
        let status = Command::new("sh")
            .arg("-c")
            .arg(build)
            .current_dir(&dest)
            .status()
            .with_context(|| format!("running build for {dirname}"))?;
        if !status.success() {
            anyhow::bail!("build for {dirname} returned {status}");
        }
    }

    Ok((rev_tracked, sha))
}

fn pull_to_branch_tip(install_root: &Path, plugin: &Plugin) -> Result<(String, String)> {
    let dirname = plugin_dirname(plugin)?;
    let dest = install_root.join(&dirname);
    if !dest.exists() {
        return ensure_clone(install_root, plugin);
    }
    let rev = plugin.rev.clone().unwrap_or_else(|| String::from("HEAD"));
    if rev == "HEAD" {
        run_git(&["fetch", "--depth=1", "origin"], Some(&dest))?;
        // checkout the upstream default branch tip
        let default_branch = run_git(&["symbolic-ref", "refs/remotes/origin/HEAD"], Some(&dest))
            .unwrap_or_else(|_| String::from("refs/remotes/origin/main"));
        let branch_name = default_branch
            .rsplit_once('/')
            .map(|(_, x)| x.to_string())
            .unwrap_or_else(|| String::from("main"));
        run_git(
            &["reset", "--hard", &format!("origin/{branch_name}")],
            Some(&dest),
        )?;
    } else {
        run_git(
            &[
                "fetch",
                "--depth=1",
                "origin",
                &format!("+{rev}:refs/pluvgo/{rev}"),
            ],
            Some(&dest),
        )
        .or_else(|_| run_git(&["fetch", "--depth=1", "origin", &rev], Some(&dest)))?;
        run_git(
            &[
                "-c",
                "advice.detachedHead=false",
                "checkout",
                "--quiet",
                "FETCH_HEAD",
            ],
            Some(&dest),
        )?;
    }
    let sha = run_git(&["rev-parse", "HEAD"], Some(&dest))?;
    Ok((rev, sha))
}

fn cmd_install(spec: &Spec, install_root: &Path, lock_path: &Path) -> Result<()> {
    fs::create_dir_all(install_root)?;
    let bar = make_bar(spec.plugin.len() as u64);
    let started = Instant::now();
    let results: Vec<Result<(String, String, String)>> = spec
        .plugin
        .par_iter()
        .map(|p| {
            let r = ensure_clone(install_root, p)?;
            bar.inc(1);
            Ok((plugin_dirname(p)?, r.0, r.1))
        })
        .collect();
    bar.finish_and_clear();

    let mut lock = Lock::default();
    let mut errors = 0;
    for (i, r) in results.into_iter().enumerate() {
        match r {
            Ok((dirname, rev, sha)) => {
                let p = &spec.plugin[i];
                lock.plugins.insert(
                    dirname,
                    LockEntry {
                        repo: p.repo.clone(),
                        rev,
                        sha,
                    },
                );
            }
            Err(e) => {
                let p = &spec.plugin[i];
                eprintln!("  fail {}: {e}", p.repo);
                errors += 1;
            }
        }
    }
    write_lock(lock_path, &lock)?;
    println!(
        "installed {} plugin{} in {:.2}s ({} errors)",
        lock.plugins.len(),
        if lock.plugins.len() == 1 { "" } else { "s" },
        started.elapsed().as_secs_f32(),
        errors,
    );
    Ok(())
}

fn cmd_update(spec: &Spec, install_root: &Path, lock_path: &Path) -> Result<()> {
    let bar = make_bar(spec.plugin.len() as u64);
    let started = Instant::now();
    let results: Vec<Result<(String, String, String)>> = spec
        .plugin
        .par_iter()
        .map(|p| {
            let r = pull_to_branch_tip(install_root, p)?;
            bar.inc(1);
            Ok((plugin_dirname(p)?, r.0, r.1))
        })
        .collect();
    bar.finish_and_clear();

    let mut lock = Lock::default();
    for (i, r) in results.into_iter().enumerate() {
        if let Ok((dirname, rev, sha)) = r {
            let p = &spec.plugin[i];
            lock.plugins.insert(
                dirname,
                LockEntry {
                    repo: p.repo.clone(),
                    rev,
                    sha,
                },
            );
        }
    }
    write_lock(lock_path, &lock)?;
    println!(
        "updated {} plugin{} in {:.2}s",
        lock.plugins.len(),
        if lock.plugins.len() == 1 { "" } else { "s" },
        started.elapsed().as_secs_f32(),
    );
    Ok(())
}

fn cmd_list(_spec: &Spec, lock_path: &Path) -> Result<()> {
    let lock = read_lock(lock_path)?;
    if lock.plugins.is_empty() {
        println!("nothing installed yet. run `pluvgo install`.");
        return Ok(());
    }
    let widest = lock.plugins.keys().map(|k| k.len()).max().unwrap_or(0);
    for (name, entry) in &lock.plugins {
        println!(
            "{:width$}  {}  {}",
            name,
            &entry.sha[..7],
            entry.repo,
            width = widest
        );
    }
    Ok(())
}

fn cmd_lock(spec: &Spec, install_root: &Path, lock_path: &Path) -> Result<()> {
    let mut lock = Lock::default();
    for p in &spec.plugin {
        let dirname = plugin_dirname(p)?;
        let dest = install_root.join(&dirname);
        if !dest.exists() {
            continue;
        }
        let sha = run_git(&["rev-parse", "HEAD"], Some(&dest))?;
        lock.plugins.insert(
            dirname,
            LockEntry {
                repo: p.repo.clone(),
                rev: p.rev.clone().unwrap_or_else(|| String::from("HEAD")),
                sha,
            },
        );
    }
    write_lock(lock_path, &lock)?;
    println!("wrote {}", lock_path.display());
    Ok(())
}

fn cmd_init(config_path: &Path) -> Result<()> {
    if config_path.exists() {
        anyhow::bail!(
            "{} already exists, refusing to overwrite",
            config_path.display()
        );
    }
    let example = r#"# pluvgo.toml: declare every plugin here, run `pluvgo install`.
# generated by `pluvgo init`. edit and re-run.

# install_dir defaults to $XDG_DATA_HOME/nvim/pluvgo (or ~/.local/share/nvim/pluvgo).
# shim_path defaults to $XDG_CONFIG_HOME/nvim/lua/pluvgo_runtime.lua.

[[plugin]]
repo = "nvim-treesitter/nvim-treesitter"
build = "make"

[[plugin]]
repo = "nvim-telescope/telescope.nvim"
rev = "0.1.x"

[[plugin]]
repo = "neovim/nvim-lspconfig"

[[plugin]]
repo = "folke/tokyonight.nvim"
"#;
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(config_path, example)?;
    println!("wrote {}", config_path.display());
    println!("now add `require('pluvgo_runtime')` to your init.lua and run `pluvgo install`.");
    Ok(())
}

fn cmd_doctor(spec_path: &Path, install_root: &Path, lock_path: &Path) -> Result<()> {
    let nvim = run_command_short("nvim", &["--version"]).unwrap_or_else(|_| "missing".into());
    let git = run_command_short("git", &["--version"]).unwrap_or_else(|_| "missing".into());
    println!("pluvgo doctor");
    println!("  spec       {}", spec_path.display());
    println!(
        "  spec.exists {}",
        if spec_path.exists() { "yes" } else { "no" }
    );
    println!("  install    {}", install_root.display());
    println!("  lock       {}", lock_path.display());
    println!("  shim       {}", default_shim_path()?.display());
    println!("  nvim       {}", nvim.lines().next().unwrap_or("?"));
    println!("  git        {git}");
    println!("  cpus       {}", num_cpus());
    Ok(())
}

fn cmd_shim(spec: &Spec, install_root: &Path, shim_path: &Path) -> Result<()> {
    let mut lines = Vec::new();
    lines.push(String::from(
        "-- pluvgo: generated runtime shim. do not edit by hand.",
    ));
    lines.push(String::from(
        "-- regenerate with `pluvgo shim` or any of `install`/`update`/`lock`.",
    ));
    lines.push(String::new());
    lines.push(String::from("local M = {}"));
    lines.push(String::new());
    lines.push(String::from("local function add(p)"));
    lines.push(String::from("  vim.opt.runtimepath:prepend(p)"));
    lines.push(String::from("  local after = p .. '/after'"));
    lines.push(String::from("  if vim.fn.isdirectory(after) == 1 then"));
    lines.push(String::from("    vim.opt.runtimepath:append(after)"));
    lines.push(String::from("  end"));
    lines.push(String::from("end"));
    lines.push(String::new());
    for p in &spec.plugin {
        if !p.enabled {
            continue;
        }
        let dirname = plugin_dirname(p)?;
        let dest = install_root.join(&dirname);
        lines.push(format!(
            "add({})",
            lua_string(dest.to_string_lossy().as_ref())
        ));
    }
    lines.push(String::new());
    lines.push(String::from("return M"));

    if let Some(parent) = shim_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let body = lines.join("\n") + "\n";
    let mut h = Sha256::new();
    h.update(body.as_bytes());
    let digest = hex::encode(h.finalize());
    fs::write(shim_path, &body)?;
    println!(
        "wrote {} ({} bytes, sha256 {})",
        shim_path.display(),
        body.len(),
        &digest[..16]
    );
    Ok(())
}

fn lua_string(s: &str) -> String {
    let escaped = s.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn run_command_short(prog: &str, args: &[&str]) -> Result<String> {
    let out = Command::new(prog).args(args).output()?;
    if !out.status.success() {
        anyhow::bail!("{prog} {:?} failed", args);
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn num_cpus() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
}

fn make_bar(total: u64) -> ProgressBar {
    let bar = ProgressBar::new(total);
    bar.set_style(
        ProgressStyle::with_template("[{bar:40}] {pos}/{len} {msg}")
            .unwrap()
            .progress_chars("=> "),
    );
    bar
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    let spec_path = match &cli.config {
        Some(p) => p.clone(),
        None => default_config_path()?,
    };

    match cli.cmd {
        Cmd::Init => return cmd_init(&spec_path),
        Cmd::Doctor => {
            let install_root = default_install_dir()?;
            let lock_path = default_lock_path()?;
            return cmd_doctor(&spec_path, &install_root, &lock_path);
        }
        _ => {}
    }

    if !spec_path.exists() {
        eprintln!(
            "no spec at {}. run `pluvgo init` to scaffold one.",
            spec_path.display()
        );
        std::process::exit(2);
    }
    let spec = read_spec(&spec_path)?;

    let install_root = spec
        .install_dir
        .clone()
        .unwrap_or_else(|| default_install_dir().expect("install dir"));
    let shim_path = spec
        .shim_path
        .clone()
        .unwrap_or_else(|| default_shim_path().expect("shim path"));
    let lock_path = default_lock_path()?;

    match cli.cmd {
        Cmd::Install => {
            cmd_install(&spec, &install_root, &lock_path)?;
            cmd_shim(&spec, &install_root, &shim_path)?;
        }
        Cmd::Update => {
            cmd_update(&spec, &install_root, &lock_path)?;
            cmd_shim(&spec, &install_root, &shim_path)?;
        }
        Cmd::List => cmd_list(&spec, &lock_path)?,
        Cmd::Lock => cmd_lock(&spec, &install_root, &lock_path)?,
        Cmd::Shim => cmd_shim(&spec, &install_root, &shim_path)?,
        Cmd::Check => cmd_check(&spec, &install_root, &lock_path)?,
        Cmd::Init | Cmd::Doctor => unreachable!(),
    }

    Ok(())
}

fn cmd_check(spec: &Spec, install_root: &Path, lock_path: &Path) -> Result<()> {
    let lock = read_lock(lock_path)?;
    if lock.plugins.is_empty() {
        eprintln!(
            "no lockfile at {}. run `pluvgo install` first.",
            lock_path.display()
        );
        std::process::exit(2);
    }
    let mut mismatches = 0usize;
    let mut checked = 0usize;
    for p in &spec.plugin {
        let dirname = plugin_dirname(p)?;
        let dest = install_root.join(&dirname);
        if !dest.exists() {
            eprintln!("  missing  {dirname}  (not installed)");
            mismatches += 1;
            continue;
        }
        let sha_disk = run_git(&["rev-parse", "HEAD"], Some(&dest))?;
        match lock.plugins.get(&dirname) {
            Some(entry) if entry.sha == sha_disk => {
                checked += 1;
            }
            Some(entry) => {
                eprintln!(
                    "  drift    {dirname}  lock={}  disk={}",
                    &entry.sha[..7],
                    &sha_disk[..7]
                );
                mismatches += 1;
            }
            None => {
                eprintln!("  unknown  {dirname}  (in spec, not in lock)");
                mismatches += 1;
            }
        }
    }
    if mismatches == 0 {
        println!("ok  {} plugin(s) match the lockfile", checked);
        Ok(())
    } else {
        eprintln!(
            "{mismatches} mismatch(es) of {} checked",
            checked + mismatches
        );
        std::process::exit(1);
    }
}
