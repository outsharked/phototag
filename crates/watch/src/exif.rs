//! Reading and writing keywords with exiftool.
//!
//! One `exiftool -stay_open True -@ -` process is kept alive and reused for
//! every file: starting Perl and exiftool per file is the slow part, and it
//! adds up over a ~40k-photo library on a network share. Commands go through
//! a blocking mutex on a `spawn_blocking` thread (not tokio pipes), so the
//! shared process works from any tokio runtime, including each test's own.

use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{bail, Context, Result};

use crate::regions::{FilePeople, PeopleEdit};

struct Proc {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr: BufReader<ChildStderr>,
    seq: u64,
}

impl Proc {
    fn spawn() -> Result<Proc> {
        let mut cmd = Command::new("exiftool");
        cmd.args(["-stay_open", "True", "-@", "-"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // With -stay_open, exiftool keeps polling stdin after EOF, so it would
        // outlive us (a short `--backfill` run would leave a Perl process
        // behind each time). Have the kernel kill it when the thread that
        // spawned it exits. That is the *thread*, not the process, so it must be
        // spawned from a thread that lives as long as we do: see `spawn_child`.
        // (Spawned from tokio's blocking pool, it was killed whenever that
        // thread sat idle for 10 s, sometimes mid-write, leaving a
        // `_exiftool_tmp` file behind that blocked every later write.)
        #[cfg(target_os = "linux")]
        unsafe {
            use std::os::unix::process::CommandExt;
            cmd.pre_exec(|| {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = spawn_child(cmd).context("starting exiftool (is it installed?)")?;
        Ok(Proc {
            stdin: child.stdin.take().context("exiftool stdin")?,
            stdout: BufReader::new(child.stdout.take().context("exiftool stdout")?),
            stderr: BufReader::new(child.stderr.take().context("exiftool stderr")?),
            child,
            seq: 0,
        })
    }

    /// Runs one command (one argument per line, as `-@ -` expects) and
    /// returns its (stdout, stderr). exiftool prints `{readyN}` on stdout
    /// when a command is done; `-echo4` puts our own marker on stderr after
    /// processing, so both streams can be read to a known end.
    fn exec(&mut self, args: &[String]) -> Result<(String, String)> {
        self.seq += 1;
        let ready = format!("{{ready{}}}", self.seq);
        let done = format!("{{done{}}}", self.seq);
        let mut script = String::new();
        for a in args {
            script.push_str(a);
            script.push('\n');
        }
        script.push_str(&format!("-echo4\n{done}\n-execute{}\n", self.seq));
        self.stdin.write_all(script.as_bytes())?;
        self.stdin.flush()?;
        Ok((
            read_until_marker(&mut self.stdout, &ready)?,
            read_until_marker(&mut self.stderr, &done)?,
        ))
    }
}

/// Spawns `cmd` from one thread kept for the life of the process, so a parent-death signal set in
/// `pre_exec` fires only when the whole process ends.
fn spawn_child(cmd: Command) -> std::io::Result<Child> {
    type Request = (Command, std::sync::mpsc::Sender<std::io::Result<Child>>);
    static SPAWNER: OnceLock<Mutex<std::sync::mpsc::Sender<Request>>> = OnceLock::new();
    let spawner = SPAWNER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Request>();
        std::thread::Builder::new()
            .name("exiftool-spawner".into())
            .spawn(move || {
                for (mut cmd, reply) in rx {
                    let _ = reply.send(cmd.spawn());
                }
            })
            .expect("starting the exiftool spawner thread");
        Mutex::new(tx)
    });
    let (reply_tx, reply_rx) = std::sync::mpsc::channel();
    spawner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .send((cmd, reply_tx))
        .map_err(|_| std::io::Error::other("exiftool spawner thread is gone"))?;
    reply_rx
        .recv()
        .map_err(|_| std::io::Error::other("exiftool spawner thread is gone"))?
}

/// exiftool writes `<file>_exiftool_tmp` and renames it over the file; if it is killed in between,
/// the temp file stays and every later write to that file fails ("Temporary file already
/// exists"). Writes here are serialised, so one older than `STALE_TMP` is left over: remove it.
const STALE_TMP: std::time::Duration = std::time::Duration::from_secs(120);

fn remove_stale_tmp(path: &Path) {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push("_exiftool_tmp");
    let tmp = std::path::PathBuf::from(tmp);
    let Ok(meta) = std::fs::metadata(&tmp) else {
        return;
    };
    let age = meta
        .modified()
        .ok()
        .and_then(|m| m.elapsed().ok())
        .unwrap_or_default();
    if age >= STALE_TMP {
        match std::fs::remove_file(&tmp) {
            Ok(()) => {
                tracing::warn!(path = %tmp.display(), "removed a leftover exiftool temp file")
            }
            Err(e) => {
                tracing::warn!(path = %tmp.display(), "can't remove a leftover exiftool temp file: {e}")
            }
        }
    }
}

fn read_until_marker(r: &mut impl BufRead, marker: &str) -> Result<String> {
    let mut out = String::new();
    loop {
        let mut line = String::new();
        if r.read_line(&mut line)? == 0 {
            bail!("exiftool exited unexpectedly");
        }
        if line.trim_end() == marker {
            return Ok(out);
        }
        out.push_str(&line);
    }
}

/// A shared, long-lived exiftool process. Cheap to clone.
#[derive(Clone, Default)]
pub struct ExifTool {
    proc: Arc<Mutex<Option<Proc>>>,
}

impl ExifTool {
    pub fn new() -> Self {
        Self::default()
    }

    /// Runs a command, starting exiftool if needed. If the process has died
    /// (I/O error or EOF), it is restarted once and the command retried.
    fn run_blocking(&self, args: &[String]) -> Result<(String, String)> {
        for a in args {
            if a.contains('\n') || a.contains('\r') {
                bail!("exiftool argument contains a line break: {a:?}");
            }
        }
        let mut guard = self.proc.lock().unwrap_or_else(|e| e.into_inner());
        for attempt in 0..2 {
            if guard.is_none() {
                *guard = Some(Proc::spawn()?);
            }
            match guard.as_mut().expect("just set").exec(args) {
                Ok(out) => return Ok(out),
                Err(e) => {
                    if let Some(mut p) = guard.take() {
                        let _ = p.child.kill();
                        let _ = p.child.wait();
                    }
                    if attempt == 1 {
                        return Err(e.context("exiftool failed twice"));
                    }
                    tracing::warn!("exiftool process failed ({e:#}); restarting");
                }
            }
        }
        unreachable!()
    }

    async fn run(&self, args: Vec<String>) -> Result<(String, String)> {
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.run_blocking(&args))
            .await
            .context("exiftool task panicked")?
    }

    /// The file's keywords: `IPTC:Keywords` and `XMP-dc:Subject` together,
    /// IPTC order first, duplicates dropped (empty if neither is set). Both
    /// are read because PNG has no IPTC, and other tools may set only one.
    pub async fn read_keywords(&self, path: &Path) -> Result<Vec<String>> {
        Ok(self.read_meta(path).await?.keywords)
    }

    /// Keywords (see [`ExifTool::read_keywords`]), the description and when the photo was taken,
    /// in one exiftool call. The description is `XMP-dc:Description`, else
    /// `IPTC:Caption-Abstract`; `EXIF:ImageDescription` is ignored because cameras fill it with
    /// junk ("OLYMPUS DIGITAL CAMERA"). `taken` is `YYYY-MM` from `DateTimeOriginal`, else
    /// `CreateDate`.
    pub async fn read_meta(&self, path: &Path) -> Result<FileMeta> {
        let args = vec![
            "-charset".into(),
            "iptc=UTF8".into(),
            "-j".into(),
            "-IPTC:Keywords".into(),
            "-XMP-dc:Subject".into(),
            "-XMP-dc:Description".into(),
            "-IPTC:Caption-Abstract".into(),
            "-EXIF:DateTimeOriginal".into(),
            "-EXIF:CreateDate".into(),
            path_arg(path)?,
        ];
        let (stdout, stderr) = self.run(args).await?;
        if let Some(err) = error_line(&stderr) {
            bail!("exiftool could not read {}: {err}", path.display());
        }
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&stdout)
            .with_context(|| format!("parsing exiftool JSON output for {}", path.display()))?;
        let obj = parsed
            .into_iter()
            .next()
            .with_context(|| format!("exiftool returned no JSON object for {}", path.display()))?;

        let mut keywords: Vec<String> = Vec::new();
        for key in ["Keywords", "Subject"] {
            for kw in json_list(obj.get(key), key, path)? {
                if !keywords.contains(&kw) {
                    keywords.push(kw);
                }
            }
        }
        let text = |key: &str| {
            obj.get(key)
                .and_then(json_value_to_keyword)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let description = text("Description").or_else(|| text("Caption-Abstract"));
        let taken = text("DateTimeOriginal")
            .and_then(|d| year_month(&d))
            .or_else(|| text("CreateDate").and_then(|d| year_month(&d)));
        Ok(FileMeta {
            keywords,
            description,
            taken,
        })
    }

    /// The face regions and keywords in a file (see `regions.rs`).
    pub async fn read_people(&self, path: &Path) -> Result<FilePeople> {
        let mut args: Vec<String> = [
            "-charset",
            "iptc=UTF8",
            "-j",
            "-n",
            "-struct",
            "-IPTC:Keywords",
            "-XMP-dc:Subject",
            "-XMP-mwg-rs:RegionInfo",
            "-IFD0:Orientation",
            "-ImageWidth",
            "-ImageHeight",
        ]
        .map(str::to_string)
        .to_vec();
        args.push(path_arg(path)?);
        let (stdout, stderr) = self.run(args).await?;
        if let Some(err) = error_line(&stderr) {
            bail!("exiftool could not read {}: {err}", path.display());
        }
        let parsed: Vec<serde_json::Value> = serde_json::from_str(&stdout)
            .with_context(|| format!("parsing exiftool JSON output for {}", path.display()))?;
        let obj = parsed
            .into_iter()
            .next()
            .with_context(|| format!("exiftool returned no JSON object for {}", path.display()))?;
        let mut keywords: Vec<String> = Vec::new();
        for key in ["Keywords", "Subject"] {
            for kw in json_list(obj.get(key), key, path)? {
                if !keywords.contains(&kw) {
                    keywords.push(kw);
                }
            }
        }
        let number = |key: &str| obj.get(key).and_then(serde_json::Value::as_u64);
        Ok(FilePeople {
            orientation: number("Orientation")
                .filter(|o| (1..=8).contains(o))
                .unwrap_or(1) as u8,
            width: number("ImageWidth").unwrap_or(0) as u32,
            height: number("ImageHeight").unwrap_or(0) as u32,
            info: obj.get("RegionInfo").cloned().unwrap_or_default(),
            keywords,
        })
    }

    /// Writes names into a file, in one go. Like [`ExifTool::write_tags`] it keeps the file's
    /// modification time and leaves no backup.
    pub async fn write_people(&self, path: &Path, edit: &PeopleEdit, root: &str) -> Result<()> {
        let mut args: Vec<String> = ["-overwrite_original", "-P", "-charset", "iptc=UTF8"]
            .map(str::to_string)
            .to_vec();
        args.extend(edit.args(root, !is_png(path)));
        self.write(path, args).await
    }

    /// Replaces the file's keyword list with `keywords`, in place (no
    /// `_original` backup) and keeping the file's modification time. Writes
    /// both `IPTC:Keywords` and `XMP-dc:Subject`, except for PNG, which has
    /// no IPTC block and gets XMP only.
    pub async fn write_keywords(&self, path: &Path, keywords: &[String]) -> Result<()> {
        self.write_tags(path, keywords, None).await
    }

    /// [`ExifTool::write_keywords`], and also sets the description
    /// (`XMP-dc:Description`, plus `IPTC:Caption-Abstract` except for PNG) when one is given.
    pub async fn write_tags(
        &self,
        path: &Path,
        keywords: &[String],
        description: Option<&str>,
    ) -> Result<()> {
        if keywords.is_empty() {
            bail!(
                "refusing to write an empty keyword list to {}",
                path.display()
            );
        }
        let png = is_png(path);

        let mut args: Vec<String> = vec![
            "-overwrite_original".into(),
            "-P".into(),
            "-charset".into(),
            "iptc=UTF8".into(),
        ];
        for kw in keywords {
            if !png {
                args.push(format!("-IPTC:Keywords={kw}"));
            }
            args.push(format!("-XMP-dc:Subject={kw}"));
        }
        if let Some(d) = description {
            if !png {
                args.push(format!("-IPTC:Caption-Abstract={d}"));
            }
            args.push(format!("-XMP-dc:Description={d}"));
        }
        self.write(path, args).await
    }

    /// Runs exiftool with `args` on `path`, and makes sure that it wrote the file.
    async fn write(&self, path: &Path, mut args: Vec<String>) -> Result<()> {
        args.push(path_arg(path)?);

        remove_stale_tmp(path);
        let (stdout, stderr) = self.run(args).await?;
        if let Some(err) = error_line(&stderr) {
            bail!("exiftool could not write {}: {err}", path.display());
        }
        if !(stdout.contains("1 image files updated") || stdout.contains("1 image files unchanged"))
        {
            bail!(
                "exiftool did not update {}: {}{}",
                path.display(),
                stdout.trim(),
                stderr.trim()
            );
        }
        Ok(())
    }

    /// Kills the running exiftool process, to test the restart path.
    #[doc(hidden)]
    pub fn kill_for_test(&self) {
        if let Some(p) = self.proc.lock().unwrap().as_mut() {
            let _ = p.child.kill();
            let _ = p.child.wait();
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        // exiftool -stay_open keeps polling stdin even after EOF or
        // "-stay_open False" without -execute, so waiting for a clean exit
        // can hang; it holds no state worth flushing, so just end it.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// What phototag reads from a file's metadata.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileMeta {
    pub keywords: Vec<String>,
    pub description: Option<String>,
    /// `YYYY-MM`.
    pub taken: Option<String>,
}

/// `2014:07:19 15:59:04` (exiftool's date form) to `2014-07`; `None` for zero or odd dates.
fn year_month(d: &str) -> Option<String> {
    let b = d.as_bytes();
    if b.len() < 7
        || !b[..4].iter().all(u8::is_ascii_digit)
        || !b[5..7].iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    let (y, m) = (&d[..4], &d[5..7]);
    if y == "0000" || m == "00" {
        return None;
    }
    Some(format!("{y}-{m}"))
}

/// PNG has no IPTC block.
fn is_png(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("png"))
}

/// The path as an exiftool argument. `--` can't be used to end options in
/// `-stay_open` mode (it would turn the `-echo4`/`-execute` lines that follow
/// into file names), so a relative path starting with `-` gets `./` instead.
fn path_arg(path: &Path) -> Result<String> {
    let s = path
        .to_str()
        .with_context(|| format!("path is not valid UTF-8: {}", path.display()))?;
    Ok(if s.starts_with('-') {
        format!("./{s}")
    } else {
        s.to_string()
    })
}

/// The first `Error:` line exiftool printed, if any (warnings are ignored).
fn error_line(stderr: &str) -> Option<&str> {
    stderr.lines().find(|l| l.trim_start().starts_with("Error"))
}

fn json_list(value: Option<&serde_json::Value>, key: &str, path: &Path) -> Result<Vec<String>> {
    Ok(match value {
        None => Vec::new(),
        Some(serde_json::Value::Array(arr)) => {
            let mut keywords = Vec::with_capacity(arr.len());
            for v in arr {
                match json_value_to_keyword(v) {
                    Some(kw) => keywords.push(kw),
                    None => bail!(
                        "unexpected element in {key} array for {}: {:?}",
                        path.display(),
                        v
                    ),
                }
            }
            keywords
        }
        Some(v) => match json_value_to_keyword(v) {
            Some(kw) => vec![kw],
            None => bail!(
                "unexpected JSON shape for {key} on {}: {:?}",
                path.display(),
                v
            ),
        },
    })
}

/// Converts a single exiftool JSON scalar to its keyword text. exiftool's
/// `-j` output emits list values that look like numbers or booleans
/// (e.g. a keyword of `"2024"` or `"true"`) as native JSON numbers/bools
/// rather than strings, so all three scalar shapes must be accepted or a
/// legitimate keyword would silently vanish.
///
/// Integer-looking keyword text round-trips exactly; a keyword that looks
/// like a decimal number (e.g. `"1.50"`) may be reformatted (e.g. to
/// `"1.5"`) due to JSON number parsing -- not worth chasing further with
/// `arbitrary_precision` for this narrow a case.
fn json_value_to_keyword(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Some(i.to_string())
            } else if let Some(u) = n.as_u64() {
                Some(u.to_string())
            } else {
                Some(n.to_string())
            }
        }
        serde_json::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// The process-wide exiftool used by the free functions below.
pub fn shared() -> &'static ExifTool {
    static SHARED: OnceLock<ExifTool> = OnceLock::new();
    SHARED.get_or_init(ExifTool::new)
}

/// [`ExifTool::read_keywords`] on the shared process.
pub async fn read_keywords(path: &Path) -> Result<Vec<String>> {
    shared().read_keywords(path).await
}

/// [`ExifTool::read_meta`] on the shared process.
pub async fn read_meta(path: &Path) -> Result<FileMeta> {
    shared().read_meta(path).await
}

/// [`ExifTool::write_tags`] on the shared process.
pub async fn write_tags(path: &Path, keywords: &[String], description: Option<&str>) -> Result<()> {
    shared().write_tags(path, keywords, description).await
}

/// True if the file has any keyword at all, regardless of content.
pub async fn has_keywords(path: &Path) -> Result<bool> {
    Ok(!read_keywords(path).await?.is_empty())
}

/// [`ExifTool::write_keywords`] on the shared process.
pub async fn write_keywords(path: &Path, keywords: &[String]) -> Result<()> {
    shared().write_keywords(path, keywords).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The bug this guards against: exiftool died with the tokio blocking thread that started it,
    /// which tokio retires after 10 idle seconds. Here the spawning thread ends at once.
    #[test]
    fn exiftool_outlives_the_thread_that_started_it() {
        let tool = ExifTool::new();
        let t = tool.clone();
        std::thread::spawn(move || t.run_blocking(&["-ver".to_string()]).unwrap())
            .join()
            .unwrap();
        let pid = tool.proc.lock().unwrap().as_ref().unwrap().child.id();
        std::thread::sleep(std::time::Duration::from_millis(300));
        let mut guard = tool.proc.lock().unwrap();
        let alive = guard.as_mut().unwrap().child.try_wait().unwrap().is_none();
        assert!(alive, "exiftool (pid {pid}) died with its spawning thread");
    }

    #[test]
    fn a_leftover_temp_file_is_removed_before_writing_and_a_fresh_one_kept() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "a.jpg");
        let tmp = dir.path().join("a.jpg_exiftool_tmp");
        std::fs::write(&tmp, b"partial").unwrap();
        remove_stale_tmp(&path);
        assert!(tmp.exists(), "a fresh temp file may be a write in progress");
        let old = std::time::SystemTime::now() - STALE_TMP - std::time::Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&tmp)
            .unwrap()
            .set_modified(old)
            .unwrap();
        remove_stale_tmp(&path);
        assert!(!tmp.exists());
    }
    fn make_test_jpeg(dir: &tempfile::TempDir, name: &str) -> std::path::PathBuf {
        let path = dir.path().join(name);
        let img = image::RgbImage::new(4, 4);
        img.save(&path).expect("save test jpeg");
        path
    }

    /// Test-only helper: reads a raw tag value via exiftool, independent of
    /// the functions under test, so assertions actually verify what got
    /// written rather than just re-exercising `has_keywords`.
    async fn read_tag(path: &std::path::Path, tag: &str) -> String {
        let output = tokio::process::Command::new("exiftool")
            .arg("-charset")
            .arg("iptc=UTF8")
            .arg(format!("-{tag}"))
            .arg("-s3")
            .arg("--")
            .arg(path)
            .output()
            .await
            .expect("running exiftool to read tag");
        assert!(
            output.status.success(),
            "exiftool read failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    #[tokio::test]
    async fn reads_and_writes_the_description_and_reads_the_date() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "described.jpg");
        let meta = read_meta(&path).await.unwrap();
        assert_eq!(meta.description, None);
        assert_eq!(meta.taken, None);

        let st = tokio::process::Command::new("exiftool")
            .args([
                "-q",
                "-overwrite_original",
                "-EXIF:DateTimeOriginal=2014:07:19 15:59:04",
                "-EXIF:ImageDescription=OLYMPUS DIGITAL CAMERA",
            ])
            .arg(&path)
            .status()
            .await
            .unwrap();
        assert!(st.success());
        write_tags(
            &path,
            &["dog".to_string()],
            Some("A dog on a beach, with a ball."),
        )
        .await
        .unwrap();

        let meta = read_meta(&path).await.unwrap();
        assert_eq!(meta.keywords, vec!["dog".to_string()]);
        assert_eq!(
            meta.description.as_deref(),
            Some("A dog on a beach, with a ball.")
        );
        assert_eq!(meta.taken.as_deref(), Some("2014-07"));
        assert_eq!(
            read_tag(&path, "IPTC:Caption-Abstract").await,
            "A dog on a beach, with a ball."
        );
        // A keyword-only write leaves the description alone.
        write_keywords(&path, &["dog".to_string(), "ball".to_string()])
            .await
            .unwrap();
        assert_eq!(
            read_meta(&path).await.unwrap().description.as_deref(),
            Some("A dog on a beach, with a ball.")
        );
    }

    #[test]
    fn year_month_takes_exiftool_dates_and_rejects_zero_ones() {
        assert_eq!(
            year_month("2014:07:19 15:59:04").as_deref(),
            Some("2014-07")
        );
        assert_eq!(year_month("0000:00:00 00:00:00"), None);
        assert_eq!(year_month("2014"), None);
    }

    #[tokio::test]
    async fn fresh_image_has_no_keywords() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "fresh.jpg");

        assert!(!has_keywords(&path).await.unwrap());
    }

    #[tokio::test]
    async fn write_then_read_round_trips_keywords() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "tagged.jpg");

        write_keywords(&path, &["dog".to_string(), "beach".to_string()])
            .await
            .unwrap();

        assert!(has_keywords(&path).await.unwrap());
        assert_eq!(read_tag(&path, "IPTC:Keywords").await, "dog, beach");
        assert_eq!(read_tag(&path, "XMP-dc:Subject").await, "dog, beach");

        // No `_original` backup file should be left behind.
        let backup = dir.path().join("tagged.jpg_original");
        assert!(!backup.exists(), "unexpected backup file: {backup:?}");
    }

    #[tokio::test]
    async fn write_keywords_rejects_empty_list() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "empty.jpg");

        let result = write_keywords(&path, &[]).await;

        assert!(result.is_err());
    }

    #[tokio::test]
    async fn non_ascii_keywords_round_trip() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "unicode.jpg");

        write_keywords(&path, &["café".to_string(), "日本語".to_string()])
            .await
            .unwrap();

        assert_eq!(read_tag(&path, "IPTC:Keywords").await, "café, 日本語");
        assert_eq!(read_tag(&path, "XMP-dc:Subject").await, "café, 日本語");
    }

    #[tokio::test]
    async fn dash_prefixed_filename_is_handled() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "-weird.jpg");

        assert!(!has_keywords(&path).await.unwrap());

        write_keywords(&path, &["dog".to_string()]).await.unwrap();

        assert!(has_keywords(&path).await.unwrap());
        assert_eq!(read_tag(&path, "IPTC:Keywords").await, "dog");
    }

    #[tokio::test]
    async fn read_keywords_returns_empty_vec_for_fresh_image() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "fresh.jpg");

        assert_eq!(read_keywords(&path).await.unwrap(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn read_keywords_returns_single_element_vec_for_one_keyword() {
        // Regression test for the exiftool JSON quirk: a single list value
        // serializes as a bare string, not a one-element array.
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "one.jpg");
        write_keywords(&path, &["dog".to_string()]).await.unwrap();

        assert_eq!(read_keywords(&path).await.unwrap(), vec!["dog".to_string()]);
    }

    #[tokio::test]
    async fn read_keywords_returns_multi_element_vec_for_multiple_keywords() {
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "many.jpg");
        write_keywords(
            &path,
            &["dog".to_string(), "beach".to_string(), "sunset".to_string()],
        )
        .await
        .unwrap();

        assert_eq!(
            read_keywords(&path).await.unwrap(),
            vec!["dog".to_string(), "beach".to_string(), "sunset".to_string()]
        );
    }

    #[tokio::test]
    async fn read_keywords_handles_numeric_looking_single_keyword() {
        // Regression test: exiftool's -j output emits a single keyword that
        // looks like a number (e.g. a year) as a bare JSON number, not a
        // string. It must still round-trip as text, not vanish.
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "numeric.jpg");
        write_keywords(&path, &["2024".to_string()]).await.unwrap();

        assert_eq!(
            read_keywords(&path).await.unwrap(),
            vec!["2024".to_string()]
        );
    }

    #[tokio::test]
    async fn read_keywords_handles_boolean_looking_single_keyword() {
        // Regression test: same quirk, but for a keyword that looks like a
        // JSON boolean.
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "boolish.jpg");
        write_keywords(&path, &["true".to_string()]).await.unwrap();

        assert_eq!(
            read_keywords(&path).await.unwrap(),
            vec!["true".to_string()]
        );
    }

    #[tokio::test]
    async fn read_keywords_handles_numeric_and_boolean_keywords_in_a_mixed_list() {
        // Regression test: in a multi-value list, exiftool keeps
        // number/boolean-looking entries as native JSON types while other
        // entries stay strings. All of them must survive round-trip as text.
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "mixed.jpg");
        write_keywords(
            &path,
            &["2024".to_string(), "dog".to_string(), "true".to_string()],
        )
        .await
        .unwrap();

        assert_eq!(
            read_keywords(&path).await.unwrap(),
            vec!["2024".to_string(), "dog".to_string(), "true".to_string()]
        );
    }

    #[tokio::test]
    async fn read_keywords_round_trips_integer_looking_keywords_exactly() {
        // Regression test: unlike decimal-looking keywords, integer-looking
        // keyword text (including large integers) must round-trip exactly,
        // not get reformatted via lossy f64 conversion.
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "integers.jpg");
        write_keywords(&path, &["2024".to_string(), "1234567890".to_string()])
            .await
            .unwrap();

        assert_eq!(
            read_keywords(&path).await.unwrap(),
            vec!["2024".to_string(), "1234567890".to_string()]
        );
    }

    #[tokio::test]
    async fn read_keywords_still_returns_multi_element_vec_after_array_bail_refactor() {
        // Regression test: confirms the array branch's restructuring (to
        // bail on inconvertible elements) didn't change behavior for a
        // normal multi-value string list.
        let dir = tempfile::TempDir::new().unwrap();
        let path = make_test_jpeg(&dir, "array_refactor.jpg");
        write_keywords(
            &path,
            &["dog".to_string(), "beach".to_string(), "sunset".to_string()],
        )
        .await
        .unwrap();

        assert_eq!(
            read_keywords(&path).await.unwrap(),
            vec!["dog".to_string(), "beach".to_string(), "sunset".to_string()]
        );
    }

    fn make_image(dir: &tempfile::TempDir, name: &str) -> std::path::PathBuf {
        let path = dir.path().join(name);
        image::RgbImage::new(4, 4)
            .save(&path)
            .expect("save test image");
        path
    }

    fn kws(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[tokio::test]
    async fn png_round_trips_via_xmp() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_image(&dir, "a.png");
        let tool = ExifTool::new();
        tool.write_keywords(&path, &kws(&["beach", "dog"]))
            .await
            .unwrap();
        assert_eq!(
            tool.read_keywords(&path).await.unwrap(),
            kws(&["beach", "dog"])
        );
        assert_eq!(read_tag(&path, "XMP-dc:Subject").await, "beach, dog");
    }

    #[tokio::test]
    async fn tiff_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_image(&dir, "a.tif");
        let tool = ExifTool::new();
        tool.write_keywords(&path, &kws(&["forest", "deer"]))
            .await
            .unwrap();
        assert_eq!(
            tool.read_keywords(&path).await.unwrap(),
            kws(&["forest", "deer"])
        );
    }

    #[tokio::test]
    async fn rewriting_replaces_the_list() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_image(&dir, "a.jpg");
        let tool = ExifTool::new();
        tool.write_keywords(&path, &kws(&["a", "b", "c"]))
            .await
            .unwrap();
        tool.write_keywords(&path, &kws(&["a", "c"])).await.unwrap();
        assert_eq!(tool.read_keywords(&path).await.unwrap(), kws(&["a", "c"]));
        assert_eq!(read_tag(&path, "XMP-dc:Subject").await, "a, c");
    }

    #[tokio::test]
    async fn write_keeps_modification_time() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_image(&dir, "a.jpg");
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old)
            .unwrap();
        ExifTool::new()
            .write_keywords(&path, &kws(&["x"]))
            .await
            .unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().modified().unwrap(), old);
    }

    #[tokio::test]
    async fn reads_xmp_only_keywords() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_image(&dir, "a.jpg");
        let status = std::process::Command::new("exiftool")
            .args(["-overwrite_original", "-XMP-dc:Subject=only-xmp", "--"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(read_keywords(&path).await.unwrap(), kws(&["only-xmp"]));
    }

    #[tokio::test]
    async fn restarts_after_the_process_dies() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_image(&dir, "a.jpg");
        let tool = ExifTool::new();
        tool.write_keywords(&path, &kws(&["one"])).await.unwrap();
        tool.kill_for_test();
        assert_eq!(tool.read_keywords(&path).await.unwrap(), kws(&["one"]));
    }

    #[tokio::test]
    async fn missing_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let tool = ExifTool::new();
        assert!(tool
            .read_keywords(&dir.path().join("nope.jpg"))
            .await
            .is_err());
        assert!(tool
            .write_keywords(&dir.path().join("nope.jpg"), &kws(&["x"]))
            .await
            .is_err());
        // The process is still usable afterwards.
        let path = make_image(&dir, "a.jpg");
        assert!(tool.read_keywords(&path).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn line_breaks_in_keywords_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = make_image(&dir, "a.jpg");
        assert!(ExifTool::new()
            .write_keywords(&path, &kws(&["a\n-execute"]))
            .await
            .is_err());
    }
}
