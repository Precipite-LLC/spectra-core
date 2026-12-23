//! Process context: paths, secret input, and the one place `WalletService` is
//! opened.
//!
//! The CLI holds no wallet model of its own — `WalletState` and
//! `ResidentState` are core's, using the same SQLite schema as the app.

use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use spectra_core::registry::Chain;
use spectra_core::secrets::backends::FileSecretStore;
use spectra_core::service::WalletService;
use spectra_core::store::state::{ResidentState, StateCommand, StateTransition, WalletState};

use crate::error::{CliError, CliResult};

/// How a command was told to read a secret.
///
/// No secret arrives as a command-line argument: not a seed phrase or its
/// passphrase, a private key, a viewing key or a password. `ps` shows another
/// user's arguments and the shell writes them to history, so an argument is
/// the one channel that leaks by default. A flag names the file or the
/// variable that holds the secret instead.
#[derive(Debug, Clone, Default)]
pub struct SecretSource {
    /// Read from this file. `-` means standard input.
    pub file: Option<String>,
    /// Read from this environment variable when it is set. The name is
    /// usually a default, so an unset variable falls through to the prompt
    /// rather than failing an interactive run.
    pub env: Option<String>,
}

impl SecretSource {
    /// A secret the command needs.
    pub fn resolve(&self, prompt: &str, file_flag: &str) -> CliResult<String> {
        let secret = self.read(prompt, file_flag)?;
        Ok(match self.file {
            Some(_) => secret.trim().to_string(),
            None => secret,
        })
    }

    /// A secret the command does without: `None` when neither a file nor a
    /// variable was named, and no prompt for it. One that was named and is
    /// empty is refused rather than taken for none, as `-` reads once another
    /// secret has used up stdin.
    ///
    /// Kept as written, but for the line ending of a file: spaces at either
    /// end of a passphrase are part of it.
    pub fn resolve_named(&self, prompt: &str, file_flag: &str) -> CliResult<Option<String>> {
        if self.file.is_none() && self.env.is_none() {
            return Ok(None);
        }
        let secret = self.read(prompt, file_flag)?;
        if secret.is_empty() {
            return Err(CliError::usage(format!("the {prompt} is empty")));
        }
        Ok(Some(secret))
    }

    /// Errors rather than prompting when stdin is not a terminal: a CLI
    /// blocked on a hidden prompt in CI is indistinguishable from one that
    /// hung.
    fn read(&self, prompt: &str, file_flag: &str) -> CliResult<String> {
        if let Some(path) = &self.file {
            return read_secret_file(path);
        }
        if let Some(name) = &self.env {
            match std::env::var(name) {
                Ok(value) => return Ok(value),
                Err(std::env::VarError::NotUnicode(_)) => {
                    return Err(CliError::usage(format!(
                        "environment variable {name} is not valid UTF-8"
                    )));
                }
                Err(std::env::VarError::NotPresent) => {}
            }
        }
        if std::io::stdin().is_terminal() {
            return rpassword::prompt_password(format!("  {prompt}: "))
                .map_err(|e| CliError::failure(format!("could not read {prompt}: {e}")));
        }
        let variable = self.env.as_deref().unwrap_or("its environment variable");
        Err(CliError::usage(format!(
            "no {prompt} available — pass --{file_flag} <path> (or `-` for stdin), \
             or set {variable}"
        )))
    }
}

/// The one wallet a command is about, named by its first argument. Every
/// command about one wallet flattens this; `--wallet` only narrows a command
/// over many.
#[derive(clap::Args)]
pub struct WalletArg {
    /// Wallet id, name or address.
    pub wallet: String,
}

impl WalletArg {
    /// The wallet the argument names, or a refusal when it names none or
    /// several.
    pub fn find(&self, ctx: &Ctx) -> CliResult<WalletState> {
        ctx.find_wallet(&self.wallet)
    }
}

/// Where a wallet's password comes from: one definition, flattened into every
/// command that opens a sealed wallet, so each reads it the same way.
#[derive(clap::Args, Debug, Clone)]
pub struct PasswordArgs {
    /// Read the wallet password from this file; `-` means stdin.
    #[arg(long, value_name = "PATH")]
    password_file: Option<String>,
    /// Read the wallet password from this environment variable.
    #[arg(long, value_name = "VAR", default_value = "SPECTRA_PASSWORD")]
    password_env: String,
}

/// Where the password of the wallet that registers a Bitcoin stake on
/// Babylon Genesis comes from, read only when that wallet has one.
#[derive(clap::Args, Debug, Clone)]
pub struct RegistrationPasswordArgs {
    /// Read the registering wallet's password from this file; `-` means
    /// stdin.
    #[arg(long, value_name = "PATH")]
    registration_password_file: Option<String>,
    /// Read the registering wallet's password from this environment
    /// variable.
    #[arg(
        long,
        value_name = "VAR",
        default_value = "SPECTRA_REGISTRATION_PASSWORD"
    )]
    registration_password_env: String,
}

impl RegistrationPasswordArgs {
    /// The password `wallet` signs with, or `None` when it has none.
    pub fn for_wallet(&self, wallet: &WalletState) -> CliResult<Option<String>> {
        if !wallet.signing.requires_password() {
            return Ok(None);
        }
        SecretSource {
            file: self.registration_password_file.clone(),
            env: Some(self.registration_password_env.clone()),
        }
        .resolve(
            "registering wallet's password",
            "registration-password-file",
        )
        .map(Some)
    }
}

impl PasswordArgs {
    /// The file, else the variable when it is set, else the prompt.
    pub fn resolve(&self) -> CliResult<String> {
        SecretSource {
            file: self.password_file.clone(),
            env: Some(self.password_env.clone()),
        }
        .resolve("password", "password-file")
    }

    /// The password `wallet` signs with, or `None` when it is not sealed
    /// with one: a wallet without a password is never asked for one.
    pub fn for_wallet(&self, wallet: &WalletState) -> CliResult<Option<String>> {
        if wallet.signing.requires_password() {
            self.resolve().map(Some)
        } else {
            Ok(None)
        }
    }
}

/// What the file says, without its last line ending.
fn read_secret_file(path: &str) -> CliResult<String> {
    let raw = if path == "-" {
        let mut buffer = String::new();
        std::io::stdin()
            .read_to_string(&mut buffer)
            .map_err(|e| CliError::failure(format!("could not read stdin: {e}")))?;
        buffer
    } else {
        std::fs::read_to_string(path)
            .map_err(|e| CliError::failure(format!("could not read {path}: {e}")))?
    };
    let secret = raw.strip_suffix('\n').unwrap_or(&raw);
    Ok(secret.strip_suffix('\r').unwrap_or(secret).to_string())
}

/// Create the data directory and keep it, and the databases in it, to their
/// owner: `0700` and `0600` on Unix, applied to what is already there too. A
/// database names every address and payment, and a Zcash one holds a viewing
/// key. The directory is what keeps others out; a database written during a
/// command (a wallet's Zcash one) takes its own mode at the next.
fn protect_data_dir(data_dir: &Path) -> std::io::Result<()> {
    let mut directory = std::fs::DirBuilder::new();
    directory.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut directory, 0o700);
    directory.create(data_dir)?;
    #[cfg(unix)]
    {
        use std::io::ErrorKind::NotFound;
        use std::os::unix::fs::PermissionsExt;
        let only_owner = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(data_dir, only_owner(0o700))?;
        for directory in [data_dir.to_path_buf(), data_dir.join("zcash")] {
            let entries = match std::fs::read_dir(&directory) {
                Err(e) if e.kind() == NotFound => continue,
                entries => entries?,
            };
            for entry in entries {
                let entry = entry?;
                // SQLite's `-wal` and `-shm` files carry the name too.
                if !entry.file_type()?.is_file()
                    || !entry.file_name().to_string_lossy().contains(".sqlite")
                {
                    continue;
                }
                match std::fs::set_permissions(entry.path(), only_owner(0o600)) {
                    // Another process closed its database: the file is gone.
                    Err(e) if e.kind() == NotFound => {}
                    result => result?,
                }
            }
        }
    }
    Ok(())
}

pub struct Ctx {
    pub rt: tokio::runtime::Runtime,
    pub data_dir: PathBuf,
    pub secrets: Arc<FileSecretStore>,
}

impl Ctx {
    /// `--data-dir`, else `SPECTRA_DATA_DIR`, else `~/.spectra`. Overridable
    /// so the acceptance script never touches the user's real wallets.
    pub fn new(data_dir: Option<PathBuf>) -> CliResult<Self> {
        let data_dir = data_dir
            .or_else(|| std::env::var_os("SPECTRA_DATA_DIR").map(PathBuf::from))
            .or_else(|| dirs::home_dir().map(|home| home.join(".spectra")))
            .ok_or_else(|| CliError::failure("cannot determine a data directory"))?;

        // SQLite needs the parent directory before the first read, so a fresh
        // install must not fail on `list`.
        protect_data_dir(&data_dir).map_err(|e| {
            CliError::failure(format!(
                "cannot create {} for this user alone: {e}",
                data_dir.display()
            ))
        })?;
        let secrets = FileSecretStore::new(data_dir.join("secrets"))
            .map_err(|e| CliError::failure(format!("cannot open secret store: {e}")))?;

        let rt = tokio::runtime::Runtime::new()
            .map_err(|e| CliError::failure(format!("cannot start async runtime: {e}")))?;

        Ok(Self {
            rt,
            data_dir,
            secrets: Arc::new(secrets),
        })
    }

    pub fn db_path(&self) -> String {
        self.data_dir
            .join("spectra.sqlite")
            .to_string_lossy()
            .into_owned()
    }

    /// The service every network command uses: its secret store, the opened
    /// store and a ready network transport, Tor included when it is on.
    ///
    /// Opened fresh per command on purpose: a short-lived process never holds
    /// a snapshot old enough to overwrite a newer store with.
    pub fn service(&self) -> CliResult<Arc<WalletService>> {
        let service = self.offline_service()?;
        self.rt.block_on(service.configure_network_runtime(
            self.data_dir.join("cache").to_string_lossy().into_owned(),
        ))?;
        self.rt.block_on(service.await_network_ready())?;
        Ok(service)
    }

    /// [`Ctx::service`], reading `chain` only through `endpoints` when the
    /// command named any.
    pub fn service_with_endpoints(
        &self,
        chain: Chain,
        endpoints: Vec<String>,
    ) -> CliResult<Arc<WalletService>> {
        let service = self.service()?;
        if !endpoints.is_empty() {
            self.rt
                .block_on(service.use_only_endpoints(chain, endpoints))?;
        }
        Ok(service)
    }

    /// The opened store without the network: editing stored settings must
    /// work offline, including turning Tor off after a failed bootstrap.
    pub fn offline_service(&self) -> CliResult<Arc<WalletService>> {
        let service = self.unopened_service()?;
        self.create_database()?;
        self.rt.block_on(service.open_state(self.db_path()))?;
        Ok(service)
    }

    /// Create the database `open_state` is about to, empty as SQLite would,
    /// so that it is its owner's alone from the start: SQLite gives the files
    /// it keeps beside a database that database's mode.
    fn create_database(&self) -> CliResult<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        match options.open(self.db_path()) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(CliError::failure(
                format!("cannot create {}: {e}", self.db_path()),
            )),
            _ => Ok(()),
        }
    }

    /// The service with its secret store but no database: for discarding a
    /// store `open_state` cannot read.
    pub fn unopened_service(&self) -> CliResult<Arc<WalletService>> {
        let service = WalletService::new_catalog()?;
        service.set_secret_store(self.secrets.clone());
        Ok(service)
    }

    pub fn state(&self) -> CliResult<ResidentState> {
        let service = self.offline_service()?;
        Ok(self.rt.block_on(service.app_state()))
    }

    pub fn apply(&self, command: StateCommand) -> CliResult<StateTransition> {
        let service = self.offline_service()?;
        Ok(self.rt.block_on(service.apply_state_command(command))?)
    }

    /// By argument, never an interactive picker: a command that needs a TTY
    /// cannot be a test.
    pub fn find_wallet(&self, needle: &str) -> CliResult<WalletState> {
        let state = self.state()?;
        let matches: Vec<&WalletState> = state
            .wallets
            .iter()
            .filter(|w| wallet_matches(w, needle))
            .collect();
        match matches.as_slice() {
            [] => Err(CliError::rejected(format!("no wallet matching {needle:?}"))),
            [one] => Ok((*one).clone()),
            many => {
                let names: Vec<&str> = many.iter().map(|w| w.name.as_str()).collect();
                Err(CliError::usage(format!(
                    "{needle:?} matches {} wallets ({}) — use the wallet id",
                    many.len(),
                    names.join(", ")
                )))
            }
        }
    }
}

fn wallet_matches(wallet: &WalletState, needle: &str) -> bool {
    wallet.id.eq_ignore_ascii_case(needle)
        || wallet.name.eq_ignore_ascii_case(needle)
        || wallet
            .address
            .as_deref()
            .is_some_and(|address| address.eq_ignore_ascii_case(needle))
}

/// Wallets carry an address by construction; the fallback keeps a malformed
/// record printable rather than panicking mid-listing.
pub fn wallet_address(wallet: &WalletState) -> &str {
    wallet.address.as_deref().unwrap_or("")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{DirBuilderExt as _, PermissionsExt as _};

    /// A directory under the system's temporary one, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            Self(std::env::temp_dir().join(format!("spectra-cli-{name}-{}", std::process::id())))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn mode(path: impl AsRef<Path>) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// The data directory and the databases in it are their owner's alone:
    /// from the start, and once an older one others could read is opened
    /// again. SQLite's own files beside an open database are too.
    #[test]
    fn only_the_owner_reads_the_data_directory_and_its_databases() {
        let scratch = Scratch::new("owner-only");
        let data = scratch.0.join("nested").join("data");
        let database = data.join("spectra.sqlite");
        let wal = data.join("spectra.sqlite-wal");

        let ctx = Ctx::new(Some(data.clone())).unwrap();
        let service = ctx.offline_service().unwrap();
        assert_eq!(mode(&data), 0o700, "a new data directory");
        assert_eq!(mode(&database), 0o600, "a new database");
        assert_eq!(mode(&wal), 0o600, "a new database's log");
        drop((service, ctx));

        let readable = |path: &Path| {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).unwrap();
        };
        std::fs::set_permissions(&data, std::fs::Permissions::from_mode(0o755)).unwrap();
        readable(&database);
        let shielded = data.join("zcash");
        std::fs::DirBuilder::new()
            .mode(0o755)
            .create(&shielded)
            .unwrap();
        let notes = data.join("notes.txt");
        for file in [
            &wal,
            &shielded.join("w.sqlite"),
            &shielded.join("w.sqlite-wal"),
            &notes,
        ] {
            std::fs::write(file, []).unwrap();
            readable(file);
        }
        Ctx::new(Some(data.clone())).unwrap();
        assert_eq!(mode(&data), 0o700, "an older data directory");
        for file in [
            &database,
            &wal,
            &shielded.join("w.sqlite"),
            &shielded.join("w.sqlite-wal"),
        ] {
            assert_eq!(mode(file), 0o600, "{}", file.display());
        }
        assert_eq!(mode(&notes), 0o644, "a file that is no database");
    }
}
