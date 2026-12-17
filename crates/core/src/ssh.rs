use crate::{
    model::{Credential, Node},
    shell_fs,
};
use anyhow::{bail, ensure, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use ssh2::Session;
use std::{
    collections::VecDeque,
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    path::Path,
    sync::mpsc::{Receiver, TryRecvError},
    thread,
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub fn handshake(host: &str, port: u16) -> Result<(Session, String)> {
    let addresses = (host, port)
        .to_socket_addrs()
        .context("Host konnte nicht aufgelöst werden")?;
    let mut socket = None;
    for addr in addresses {
        if let Ok(stream) = TcpStream::connect_timeout(&addr, Duration::from_secs(10)) {
            socket = Some(stream);
            break;
        }
    }
    let socket =
        socket.context("SSH-Verbindung fehlgeschlagen (10 Sekunden Timeout je Adresse)")?;
    socket.set_read_timeout(Some(Duration::from_secs(20)))?;
    socket.set_write_timeout(Some(Duration::from_secs(20)))?;
    let mut session = Session::new()?;
    session.set_timeout(20_000);
    session.set_tcp_stream(socket);
    session
        .handshake()
        .context("SSH-Handshake fehlgeschlagen")?;
    let (key, _) = session
        .host_key()
        .context("Server hat keinen Host-Schlüssel geliefert")?;
    let fingerprint = format!(
        "SHA256:{}",
        base64::engine::general_purpose::STANDARD_NO_PAD.encode(Sha256::digest(key))
    );
    Ok((session, fingerprint))
}

pub fn authenticate(session: &Session, credential: &Credential) -> Result<()> {
    authenticate_interactive(session, credential, |_, _, _| {
        bail!("Der Host benötigt eine interaktive Anmeldung (z. B. OTP)")
    })
}

#[derive(Clone, Serialize)]
pub struct AuthPrompt {
    pub text: String,
    pub echo: bool,
}

fn is_login_password(prompt: &str) -> bool {
    let label = prompt
        .trim()
        .trim_end_matches(':')
        .trim_end()
        .to_ascii_lowercase();
    matches!(
        label.as_str(),
        "password"
            | "passwort"
            | "login password"
            | "enter password"
            | "enter your password"
            | "benutzerpasswort"
    ) || label
        .strip_suffix("'s password")
        .is_some_and(|user| !user.is_empty() && !user.contains(char::is_whitespace))
        || label.rsplit_once(") ").is_some_and(|(prefix, field)| {
            prefix.starts_with('(') && matches!(field, "password" | "passwort")
        })
}

fn is_otp(prompt: &str) -> bool {
    let label = prompt.to_lowercase();
    label.split(|c: char| !c.is_alphanumeric()).any(|word| {
        matches!(
            word,
            "otp"
                | "totp"
                | "hotp"
                | "code"
                | "passcode"
                | "einmalpasswort"
                | "einmalcode"
                | "einmalkennwort"
                | "verifizierungscode"
                | "bestätigungscode"
                | "sicherheitscode"
                | "authentifizierungscode"
        )
    }) || label.contains("one-time password")
        || label.contains("one time password")
}

fn answer_challenge(
    prompts: &[ssh2::Prompt<'_>],
    password: &mut Option<&str>,
    answer: impl FnOnce(Vec<AuthPrompt>) -> Result<Vec<String>>,
) -> Result<Vec<String>> {
    ensure!(
        prompts.len() <= 16 && prompts.iter().all(|p| p.text.len() <= 4096),
        "Anmeldeabfrage ist zu groß"
    );
    let mut interactive = Vec::new();
    // A server can send several rounds. Consume the login password at most once.
    let mut login = None;
    for (index, prompt) in prompts.iter().enumerate() {
        if is_login_password(&prompt.text) {
            ensure!(!prompt.echo, "Unsichere Passwortabfrage des SSH-Servers");
            let value = password.take().context(
                "Der SSH-Server verlangt ein Passwort. Bitte das Benutzerpasswort der Identität prüfen.",
            )?;
            login = Some((index, value));
        } else {
            ensure!(
                is_otp(&prompt.text),
                "Unbekannte SSH-Anmeldeabfrage. Nur Einmalcodes können interaktiv eingegeben werden."
            );
            interactive.push(AuthPrompt {
                text: prompt.text.to_string(),
                echo: prompt.echo,
            });
        }
    }
    let count = interactive.len();
    let mut answers = if count == 0 {
        Vec::new()
    } else {
        answer(interactive)?
    };
    ensure!(
        answers.len() == count,
        "Anzahl der Anmeldeantworten stimmt nicht überein"
    );
    if let Some((index, value)) = login {
        answers.insert(index, value.to_owned());
    }
    Ok(answers)
}

pub fn authenticate_interactive(
    session: &Session,
    credential: &Credential,
    mut answer: impl FnMut(&str, &str, Vec<AuthPrompt>) -> Result<Vec<String>>,
) -> Result<()> {
    let methods = session
        .auth_methods(&credential.username)
        .unwrap_or("")
        .to_string();
    let primary = match credential.kind.as_str() {
        "key" => Some(session.userauth_pubkey_memory(
            &credential.username,
            None,
            &credential.secret,
            (!credential.passphrase.is_empty()).then_some(credential.passphrase.as_str()),
        )),
        "agent" => Some(session.userauth_agent(&credential.username)),
        "password" => None,
        _ => bail!("Unbekannte Authentifizierungsmethode"),
    };
    if session.authenticated() {
        return Ok(());
    }
    let methods = session
        .auth_methods(&credential.username)
        .map(str::to_string)
        .unwrap_or(methods);
    let mut last_error = primary
        .and_then(std::result::Result::err)
        .map(|e| e.to_string());
    if methods.split(',').any(|method| method == "password")
        && !credential.login_password().is_empty()
    {
        if let Err(e) = session.userauth_password(&credential.username, credential.login_password())
        {
            last_error = Some(e.to_string());
        }
    }
    if session.authenticated() {
        return Ok(());
    }
    let methods = session
        .auth_methods(&credential.username)
        .map(str::to_string)
        .unwrap_or(methods);
    if methods
        .split(',')
        .any(|method| method == "keyboard-interactive")
    {
        struct Prompter<'a, F> {
            answer: &'a mut F,
            password: Option<&'a str>,
            error: Option<anyhow::Error>,
        }
        impl<F: FnMut(&str, &str, Vec<AuthPrompt>) -> Result<Vec<String>>>
            ssh2::KeyboardInteractivePrompt for Prompter<'_, F>
        {
            fn prompt<'a>(
                &mut self,
                username: &str,
                instructions: &str,
                prompts: &[ssh2::Prompt<'a>],
            ) -> Vec<String> {
                if self.error.is_some() {
                    return vec![String::new(); prompts.len()];
                }
                let result = answer_challenge(prompts, &mut self.password, |questions| {
                    (self.answer)(username, instructions, questions)
                });
                match result {
                    Ok(answers) => answers,
                    Err(error) => {
                        self.error = Some(error);
                        vec![String::new(); prompts.len()]
                    }
                }
            }
        }
        let mut prompter = Prompter {
            answer: &mut answer,
            password: Some(credential.login_password()).filter(|value| !value.is_empty()),
            error: None,
        };
        session.set_timeout(180_000);
        let result = session.userauth_keyboard_interactive(&credential.username, &mut prompter);
        session.set_timeout(20_000);
        if let Some(error) = prompter.error {
            return Err(error);
        }
        if let Err(error) = result {
            last_error = Some(error.to_string());
        }
    }
    ensure!(
        session.authenticated(),
        "Authentifizierung fehlgeschlagen: {}",
        last_error.unwrap_or_else(|| "Keine passende Anmeldemethode verfügbar".into())
    );
    Ok(())
}

pub(crate) fn retry<T>(
    mut operation: impl FnMut() -> std::result::Result<T, ssh2::Error>,
) -> Result<T> {
    let start = Instant::now();
    loop {
        match operation() {
            Ok(value) => return Ok(value),
            Err(e) if e.code() == ssh2::ErrorCode::Session(-37) => {
                ensure!(
                    start.elapsed() < Duration::from_secs(20),
                    "Zeitüberschreitung beim SSH-Dateizugriff"
                );
                thread::sleep(Duration::from_millis(2));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

struct FileIo(ssh2::File);
impl Read for FileIo {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        retry_io(|| self.0.read(bytes))
    }
}
impl Write for FileIo {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        retry_io(|| self.0.write(bytes))
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn retry_io<T>(mut operation: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let start = Instant::now();
    loop {
        match operation() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                if start.elapsed() >= Duration::from_secs(20) {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "SSH-Dateizugriff ohne Antwort",
                    ));
                }
                thread::sleep(Duration::from_millis(2));
            }
            value => return value,
        }
    }
}

pub fn authenticated(node: &Node, credential: &Credential, expected: &str) -> Result<Session> {
    let (session, fingerprint) = handshake(&node.host, node.port)?;
    ensure!(
        fingerprint == expected,
        "HOST-SCHLÜSSEL GEÄNDERT. Verbindung wurde abgebrochen."
    );
    authenticate(&session, credential)?;
    Ok(session)
}

pub enum TerminalInput {
    Data(Vec<u8>),
    Resize(u32, u32),
    Close,
}

#[derive(Clone, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum TerminalEvent {
    Data { data: String },
    Closed { message: String },
}

pub fn start_terminal(
    session: Session,
    input: Receiver<TerminalInput>,
    output: impl Fn(TerminalEvent) + Send + 'static,
) -> Result<()> {
    session.set_blocking(false);
    let mut channel = retry(|| session.channel_session())?;
    retry(|| channel.request_pty("xterm-256color", None, Some((120, 32, 0, 0))))?;
    retry(|| channel.shell())?;
    thread::spawn(move || {
        let mut buffer = [0; 16_384];
        let mut pending = Vec::new();
        let mut queued = VecDeque::new();
        let mut queued_bytes = 0;
        let mut offset = 0;
        let mut resize = None;
        let mut latest_resize = None;
        let message = 'running: loop {
            for _ in 0..64 {
                match input.try_recv() {
                    Ok(TerminalInput::Data(data)) => {
                        if queued_bytes + pending.len() - offset + data.len() > 4 * 1024 * 1024 {
                            break 'running "Terminal-Eingabepuffer ist voll".to_string();
                        }
                        queued_bytes += data.len();
                        queued.push_back(data);
                    }
                    Ok(TerminalInput::Resize(cols, rows)) => latest_resize = Some((cols, rows)),
                    Ok(TerminalInput::Close) | Err(TryRecvError::Disconnected) => {
                        break 'running "Verbindung geschlossen".to_string()
                    }
                    Err(TryRecvError::Empty) => break,
                }
            }
            if resize.is_none() {
                resize = latest_resize.take();
            }
            if let Some((cols, rows)) = resize {
                match channel.request_pty_size(cols.max(1), rows.max(1), None, None) {
                    Ok(()) => resize = None,
                    Err(e) if e.code() == ssh2::ErrorCode::Session(-37) => {}
                    Err(e) => break format!("Terminalgröße: {e}"),
                }
            }
            // Keep the current buffer and arguments stable across EAGAIN.
            // Newly typed or pasted data waits in its own queue until then.
            if pending.is_empty() {
                if let Some(data) = queued.pop_front() {
                    queued_bytes -= data.len();
                    pending = data;
                }
            }
            if offset < pending.len() {
                match channel.write(&pending[offset..]) {
                    Ok(n) => {
                        offset += n;
                        if offset == pending.len() {
                            pending.clear();
                            offset = 0;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                    Err(e) => break e.to_string(),
                }
            }
            match channel.read(&mut buffer) {
                Ok(n) if n > 0 => output(TerminalEvent::Data {
                    data: STANDARD.encode(&buffer[..n]),
                }),
                Ok(_) if channel.eof() => break "Remote-Sitzung beendet".to_string(),
                Ok(_) => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => break e.to_string(),
            }
            thread::sleep(Duration::from_millis(8));
        };
        let _ = channel.close();
        output(TerminalEvent::Closed { message });
    });
    Ok(())
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct RemoteEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub is_link: bool,
    pub is_file: bool,
    pub size: u64,
    pub modified: u64,
    pub permissions: String,
}

pub struct Remote {
    session: Session,
    sudo: Option<Zeroizing<String>>,
    saved_password: Zeroizing<String>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum SudoOutcome {
    Enabled,
    Disabled,
    PasswordRequired { message: String },
}

impl Remote {
    pub fn new(session: Session) -> Self {
        session.set_blocking(false);
        Self {
            session,
            sudo: None,
            saved_password: Zeroizing::new(String::new()),
        }
    }

    pub fn with_password(mut self, password: String) -> Self {
        self.saved_password = Zeroizing::new(password);
        self
    }

    pub fn sudo_auto(&mut self, enabled: bool, password: Option<String>) -> Result<SudoOutcome> {
        if !enabled {
            self.set_sudo(false, String::new())?;
            return Ok(SudoOutcome::Disabled);
        }
        if let Some(password) = password {
            self.set_sudo(true, password)?;
            return Ok(SudoOutcome::Enabled);
        }
        let mut failure = match self.set_sudo(true, String::new()) {
            Ok(()) => return Ok(SudoOutcome::Enabled),
            Err(error) => error,
        };
        if !self.saved_password.is_empty() {
            match self.set_sudo(true, self.saved_password.to_string()) {
                Ok(()) => return Ok(SudoOutcome::Enabled),
                Err(error) => failure = error,
            }
        }
        // sudo/PAM implementations and policies report failures differently.
        // The probe is read-only; offer a manual password after any failed
        // automatic attempt. Real operations are never retried here.
        Ok(SudoOutcome::PasswordRequired {
            message: format!("Automatischer sudo-Zugriff fehlgeschlagen: {failure:#}"),
        })
    }

    pub fn set_sudo(&mut self, enabled: bool, password: String) -> Result<()> {
        if !enabled {
            self.sudo = None;
            return Ok(());
        }
        ensure!(
            !password.contains(['\n', '\r']),
            "sudo-Passwort enthält einen Zeilenumbruch"
        );
        let old = self.sudo.take();
        self.sudo = Some(Zeroizing::new(password));
        if let Err(e) = self.helper("check", "/", None, &mut std::io::sink(), None) {
            self.sudo = old;
            return Err(e.context(
                "sudo benötigt passende sudo-Rechte, eine Shell und GNU find auf dem Zielsystem",
            ));
        }
        Ok(())
    }

    pub fn home(&self) -> Result<String> {
        let sftp = retry(|| self.session.sftp())?;
        Ok(retry(|| sftp.realpath(Path::new(".")))?
            .to_string_lossy()
            .to_string())
    }

    pub fn permissions_read(&self, path: &str) -> Result<crate::file_permissions::Snapshot> {
        crate::file_permissions::validate_path(path)?;
        if let Some(password) = &self.sudo {
            return shell_fs::permissions_read(&self.session, password, path)
                .map(|(snapshot, _)| snapshot);
        }
        let sftp = retry(|| self.session.sftp())?;
        let stat = retry(|| sftp.lstat(Path::new(path)))?;
        ensure!(stat.is_file() || stat.is_dir(), "Berechtigungen sind nur für reguläre Dateien und Ordner verfügbar; keine Verknüpfungen");
        crate::file_permissions::Snapshot::new(
            path,
            stat.is_dir(),
            stat.perm.map(|mode| mode & 0o7777),
            stat.uid,
            stat.gid,
            (true, stat.uid.is_some() && stat.gid.is_some()),
            ("sftp", stat.perm, stat.size, stat.mtime),
        )
    }

    pub fn permissions_apply(
        &self,
        path: &str,
        expected: &str,
        change: &crate::file_permissions::Change,
        control: &crate::transfer::Control,
    ) -> Result<crate::file_permissions::Snapshot> {
        control.check()?;
        if let Some(password) = &self.sudo {
            return shell_fs::permissions_apply(
                &self.session,
                password,
                path,
                expected,
                change,
                control,
            );
        }
        let snapshot = self.permissions_read(path)?;
        snapshot.check(expected, change)?;
        let sftp = retry(|| self.session.sftp())?;
        let blank = || ssh2::FileStat {
            size: None,
            uid: None,
            gid: None,
            perm: None,
            atime: None,
            mtime: None,
        };
        if change.uid.is_some() || change.gid.is_some() {
            control.check()?;
            let mut stat = blank();
            // SFTP v3 transmits UID and GID together. Missing values must never become root (0).
            stat.uid = change.uid.or(snapshot.uid);
            stat.gid = change.gid.or(snapshot.gid);
            retry(|| sftp.setstat(Path::new(path), stat.clone()))
                .context("Eigentümer oder Gruppe konnten nicht geändert werden")?;
        }
        if let Some(mode) = change.mode {
            control.check()?;
            let mut stat = blank();
            stat.perm = Some(mode);
            retry(|| sftp.setstat(Path::new(path), stat.clone()))
                .context("Dateirechte konnten nicht geändert werden")?;
        }
        self.permissions_read(path)
    }

    pub fn list(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        ensure!(!path.contains('\0'), "Ungültiger Pfad");
        let mut entries = if self.sudo.is_some() {
            let mut output = Vec::new();
            self.helper("list", path, None, &mut output, None)?;
            shell_fs::parse_entries(path, &output)?
        } else {
            let sftp = retry(|| self.session.sftp())?;
            let mut directory = retry(|| sftp.opendir(Path::new(path)))?;
            let mut files = Vec::new();
            loop {
                match retry(|| directory.readdir()) {
                    Ok((name, stat)) => {
                        // Check the raw entry before joining: Path::file_name on
                        // "/home/lucas/." resolves to "lucas", not ".".
                        if name.as_os_str() != "." && name.as_os_str() != ".." {
                            ensure!(
                                files.len() < 100_000,
                                "SFTP-Verzeichnis enthält zu viele Einträge"
                            );
                            files.push((Path::new(path).join(name), stat));
                        }
                    }
                    Err(error)
                        if error
                            .downcast_ref::<ssh2::Error>()
                            .is_some_and(|e| e.code() == ssh2::ErrorCode::Session(-16)) =>
                    {
                        break
                    }
                    Err(error) => return Err(error),
                }
            }
            retry(|| directory.close())?;
            files
                .into_iter()
                .map(|(path, stat)| {
                    let name = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .context("Nicht-UTF-8-Dateiname wird nicht unterstützt")?
                        .to_string();
                    Ok(RemoteEntry {
                        name,
                        path: path.to_string_lossy().to_string(),
                        is_dir: stat.is_dir(),
                        is_file: stat.is_file(),
                        is_link: stat.file_type() == ssh2::FileType::Symlink,
                        size: stat.size.unwrap_or(0),
                        modified: stat.mtime.unwrap_or(0),
                        permissions: format!("{:03o}", stat.perm.unwrap_or(0) & 0o7777),
                    })
                })
                .collect::<Result<Vec<_>>>()?
        };
        entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then(a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(entries)
    }

    pub fn upload(&self, local: &Path, remote: &str) -> Result<u64> {
        self.upload_controlled(local, remote, &crate::transfer::Control::default())
    }

    pub fn upload_controlled(
        &self,
        local: &Path,
        remote: &str,
        control: &crate::transfer::Control,
    ) -> Result<u64> {
        control.check()?;
        let file = crate::transfer::open_regular(local)?;
        let size = file.metadata()?.len();
        let mut input = control.reader(file);
        if self.sudo.is_some() {
            self.helper(
                "upload",
                remote,
                Some(&mut input),
                &mut std::io::sink(),
                Some(size),
            )?;
        } else {
            let sftp = retry(|| self.session.sftp())?;
            // Exclusive creation prevents silently overwriting existing remote files.
            let mut output = FileIo(retry(|| {
                sftp.open_mode(
                    Path::new(remote),
                    ssh2::OpenFlags::WRITE | ssh2::OpenFlags::CREATE | ssh2::OpenFlags::EXCLUSIVE,
                    0o600,
                    ssh2::OpenType::File,
                )
            })?);
            std::io::copy(&mut input, &mut output)?;
            retry(|| output.0.close())?;
        }
        Ok(size)
    }

    pub fn download(&self, remote: &str, local: &Path) -> Result<u64> {
        self.download_file(remote, local, true)
    }

    pub fn download_file(&self, remote: &str, local: &Path, overwrite: bool) -> Result<u64> {
        self.download_controlled(
            remote,
            local,
            overwrite,
            &crate::transfer::Control::default(),
        )
    }

    pub fn download_controlled(
        &self,
        remote: &str,
        local: &Path,
        overwrite: bool,
        control: &crate::transfer::Control,
    ) -> Result<u64> {
        control.check()?;
        let parent = local.parent().context("Ungültiger lokaler Pfad")?;
        let mut output = tempfile::NamedTempFile::new_in(parent)?;
        if self.sudo.is_some() {
            self.helper(
                "download",
                remote,
                None,
                &mut control.writer(&mut output),
                None,
            )?;
        } else {
            let sftp = retry(|| self.session.sftp())?;
            let mut input = FileIo(retry(|| sftp.open(Path::new(remote)))?);
            std::io::copy(&mut input, &mut control.writer(&mut output))?;
            retry(|| input.0.close())?;
        }
        control.check()?;
        output.as_file().sync_all()?;
        let size = output.as_file().metadata()?.len();
        if overwrite {
            output.persist(local).map_err(|e| e.error)?;
        } else {
            output
                .persist_noclobber(local)
                .map_err(|e| e.error)
                .context("Lokale Datei existiert bereits oder kann nicht angelegt werden")?;
        }
        Ok(size)
    }

    pub fn read_text(&self, path: &str) -> Result<Zeroizing<Vec<u8>>> {
        use crate::text_files;
        ensure!(
            path.starts_with('/') && !path.contains('\0'),
            "Ungültiger Dateipfad"
        );
        if self.sudo.is_some() {
            let mut buffer = text_files::Buffer::default();
            self.helper("text_read", path, None, &mut buffer, None)?;
            text_files::validate(&buffer.0)?;
            return Ok(buffer.0);
        }
        let sftp = retry(|| self.session.sftp())?;
        let stat = retry(|| sftp.lstat(Path::new(path)))?;
        ensure!(
            stat.is_file()
                && stat
                    .size
                    .is_some_and(|size| size <= text_files::MAX_BYTES as u64),
            "Nur reguläre Textdateien bis 8 MiB öffnen; keine Verknüpfungen"
        );
        let mut file = FileIo(retry(|| sftp.open(Path::new(path)))?);
        let result = text_files::read(&mut file);
        let closed = retry(|| file.0.close());
        let bytes = result?;
        closed?;
        Ok(bytes)
    }

    pub fn replace_text(
        &self,
        path: &str,
        expected: &crate::text_files::DigestBytes,
        bytes: &[u8],
        control: &crate::transfer::Control,
    ) -> Result<()> {
        use crate::text_files;
        text_files::validate(bytes)?;
        control.check()?;
        ensure!(
            &text_files::digest(&self.read_text(path)?) == expected,
            text_files::CONFLICT
        );
        if let Some(password) = &self.sudo {
            // This mutation is attempted once. Never retry authentication after READY.
            let mut input = control.reader(std::io::Cursor::new(bytes));
            return shell_fs::execute_text_replace(
                &self.session,
                password,
                path,
                &mut input,
                bytes.len() as u64,
                &text_files::digest_hex(expected),
            );
        }
        let sftp = retry(|| self.session.sftp())?;
        let original = retry(|| sftp.lstat(Path::new(path)))?;
        ensure!(original.is_file(), "Keine reguläre Datei");
        let parent = Path::new(path).parent().context("Ungültiger Dateipfad")?;
        let temporary = parent.join(format!(".noryn-edit-{}", uuid::Uuid::new_v4()));
        let mut output = FileIo(retry(|| {
            sftp.open_mode(
                &temporary,
                ssh2::OpenFlags::WRITE | ssh2::OpenFlags::CREATE | ssh2::OpenFlags::EXCLUSIVE,
                0o600,
                ssh2::OpenType::File,
            )
        })?);
        let result = (|| {
            std::io::copy(
                &mut control.reader(std::io::Cursor::new(bytes)),
                &mut output,
            )?;
            let created = retry(|| output.0.stat())?;
            retry(|| {
                output.0.setstat(ssh2::FileStat {
                    size: None,
                    atime: None,
                    mtime: None,
                    uid: (original.uid != created.uid)
                        .then_some(original.uid)
                        .flatten(),
                    gid: (original.gid != created.gid)
                        .then_some(original.gid)
                        .flatten(),
                    perm: original.perm.map(|p| p & 0o777),
                })
            })?;
            retry(|| output.0.close())?;
            ensure!(
                &text_files::digest(&self.read_text(path)?) == expected,
                text_files::CONFLICT
            );
            control.check()?;
            crate::sftp_replace::replace(&self.session, &temporary, Path::new(path), control)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = retry(|| output.0.close());
            let _ = retry(|| sftp.unlink(&temporary));
        }
        result
    }

    pub fn remove_file(&self, path: &str) -> Result<()> {
        if self.sudo.is_some() {
            self.helper("remove_file", path, None, &mut std::io::sink(), None)?;
        } else {
            let sftp = retry(|| self.session.sftp())?;
            retry(|| sftp.unlink(Path::new(path)))?;
        }
        Ok(())
    }
    pub fn remove_dir(&self, path: &str) -> Result<()> {
        if self.sudo.is_some() {
            self.helper("remove_dir", path, None, &mut std::io::sink(), None)?;
        } else {
            let sftp = retry(|| self.session.sftp())?;
            retry(|| sftp.rmdir(Path::new(path)))?;
        }
        Ok(())
    }
    pub fn rename(&self, source: &str, target: &str) -> Result<()> {
        if let Some(password) = &self.sudo {
            shell_fs::execute_move(&self.session, password, source, target)?;
        } else {
            let sftp = retry(|| self.session.sftp())?;
            retry(|| {
                sftp.rename(
                    Path::new(source),
                    Path::new(target),
                    Some(ssh2::RenameFlags::empty()),
                )
            })?;
        }
        Ok(())
    }
    pub fn mkdir(&self, path: &str) -> Result<()> {
        if self.sudo.is_some() {
            self.helper("mkdir", path, None, &mut std::io::sink(), None)?;
        } else {
            let sftp = retry(|| self.session.sftp())?;
            retry(|| sftp.mkdir(Path::new(path), 0o755))?;
        }
        Ok(())
    }

    fn helper(
        &self,
        op: &str,
        path: &str,
        input: Option<&mut dyn Read>,
        output: &mut dyn Write,
        size: Option<u64>,
    ) -> Result<()> {
        let password = self.sudo.as_ref().context("sudo ist nicht aktiv")?;
        shell_fs::execute(&self.session, password, op, path, input, output, size)
    }
}

#[cfg(test)]
mod challenge_tests {
    use super::*;

    fn prompt(text: &str) -> ssh2::Prompt<'_> {
        ssh2::Prompt {
            text: text.into(),
            echo: false,
        }
    }

    #[test]
    fn only_otp_reaches_dialog_and_answers_keep_server_order() {
        let prompts = [
            prompt("One-time password: "),
            prompt("(user@host) Passwort: "),
            prompt("TOTP:"),
        ];
        let mut password = Some("stored");
        let answers = answer_challenge(&prompts, &mut password, |questions| {
            assert_eq!(questions.len(), 2);
            assert_eq!(questions[0].text, "One-time password: ");
            assert_eq!(questions[1].text, "TOTP:");
            Ok(vec!["first".into(), "second".into()])
        })
        .unwrap();
        assert_eq!(answers, ["first", "stored", "second"]);
        assert!(answer_challenge(&[prompt("Password:")], &mut password, |_| panic!()).is_err());
    }

    #[test]
    fn unsafe_and_unknown_questions_do_not_receive_secrets_or_open_dialogs() {
        for question in [
            ssh2::Prompt {
                echo: true,
                ..prompt("Password:")
            },
            prompt("New password:"),
            prompt("Passphrase:"),
            prompt("Security question:"),
        ] {
            assert!(answer_challenge(&[question], &mut Some("stored"), |_| panic!()).is_err());
        }
    }
}
