use crate::{
    LocalRequest,
    deposit::{Deposit, Terms},
    node::Outpoints,
};
use anyhow::{Context, Result, ensure};
use keryx_addresses::{Address, Version};
use keryx_inference::escrow_pubkey_of;
use keryx_wrpc_client::prelude::NetworkId;
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, DirBuilder, File},
    io::{ErrorKind, Write},
    path::{Path, PathBuf},
    time::Duration,
};
use tempfile::NamedTempFile;
use zeroize::Zeroizing;

const DEPOSIT_FILE: &str = "deposit.json";
/// A signed request holds its inputs this long. Past it, the chain's own view of the wallet is
/// enough: an accepted request has spent them, and reusing them voids one that never got through.
const RESERVATION: Duration = Duration::from_secs(15 * 60);
/// Signed requests, with the secret that opens their answers, are kept this long.
pub(crate) const RETENTION: Duration = Duration::from_secs(48 * 3600);
/// Where refused requests are set aside, inside the requests directory.
const REFUSED_DIR: &str = "refused";

/// Age of a file from its modification time; `None` when it cannot be read.
fn age(path: &Path) -> Option<Duration> {
    fs::metadata(path).ok()?.modified().ok()?.elapsed().ok()
}

/// Removes the regular files of `dir` older than `keep`.
pub(crate) fn prune(dir: &Path, keep: Duration) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && age(&path).is_some_and(|age| age > keep) {
            let _ = fs::remove_file(path);
        }
    }
}

/// Text of a file still within its retention; `None` when there is none.
pub(crate) fn fresh(path: &Path) -> Result<Option<String>> {
    // A clock set back leaves no age: the file still counts.
    if age(path).is_some_and(|age| age > RETENTION) {
        return Ok(None);
    }
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(crate) struct Wallet {
    pub key: Zeroizing<[u8; 32]>,
    pub address: Address,
    /// Set when the wallet key is the service key of a user's deposit: requests are paid from
    /// the deposit, not from `address`.
    pub deposit: Option<Deposit>,
}

impl Wallet {
    /// Where the funds that pay requests are held.
    pub(crate) fn funding_address(&self) -> &Address {
        self.deposit.as_ref().map_or(&self.address, |deposit| &deposit.address)
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Profile {
    network: String,
    address: String,
}

pub(crate) struct Store {
    root: PathBuf,
    jobs: PathBuf,
    _lock: File,
}

impl Store {
    pub(crate) fn open(root: &Path) -> Result<Self> {
        let mut builder = DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(root)?;
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("agent.lock"))?;
        lock.try_lock()
            .context("another local agent command uses this data directory")?;
        let jobs = root.join("signed-requests");
        builder.create(&jobs)?;
        Ok(Self {
            root: root.to_owned(),
            jobs,
            _lock: lock,
        })
    }

    pub(crate) fn wallet(&self, network: NetworkId, init: bool) -> Result<Wallet> {
        let profile_path = self.root.join("profile.json");
        let stored: Option<Profile> = match File::open(&profile_path) {
            Ok(file) => Some(serde_json::from_reader(file)?),
            Err(error) if init && error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("run keryx-agent init first"),
        };
        let name = network.to_string();
        ensure!(
            stored
                .as_ref()
                .is_none_or(|profile| profile.network == name),
            "use a separate wallet directory for {name}"
        );
        let key_path = self.root.join("wallet-key.txt");
        if stored.is_none() && !key_path.try_exists()? {
            let mut key = Zeroizing::new([0u8; 32]);
            loop {
                OsRng.fill_bytes(key.as_mut());
                if escrow_pubkey_of(&key).is_ok() {
                    break;
                }
            }
            persist(
                &key_path,
                Zeroizing::new(hex::encode(key.as_ref())).as_bytes(),
            )?;
        }
        let key_text =
            Zeroizing::new(fs::read_to_string(key_path).context("load the local wallet key")?);
        let mut key = Zeroizing::new([0u8; 32]);
        hex::decode_to_slice(key_text.trim(), key.as_mut())?;
        let address = Address::new(network.into(), Version::PubKey, &escrow_pubkey_of(&key)?);
        let expected = Profile {
            network: name,
            address: address.to_string(),
        };
        ensure!(
            stored.as_ref().is_none_or(|saved| *saved == expected),
            "the key and wallet profile do not match"
        );
        if stored.is_none() {
            persist(&profile_path, &serde_json::to_vec(&expected)?)?;
        }
        let deposit = match File::open(self.root.join(DEPOSIT_FILE)) {
            Ok(file) => {
                let terms: Terms = serde_json::from_reader(file)?;
                Some(Deposit::from_terms(&terms, &escrow_pubkey_of(&key)?, network.into())?)
            }
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error).context("load the deposit terms"),
        };
        Ok(Wallet {
            key,
            address,
            deposit,
        })
    }

    /// The deposit terms this wallet serves.
    pub(crate) fn deposit_terms(&self) -> Result<Terms> {
        let file = File::open(self.root.join(DEPOSIT_FILE)).context("this wallet serves no deposit")?;
        Ok(serde_json::from_reader(file)?)
    }

    /// Binds this wallet to a user's deposit. The terms never change afterwards.
    pub(crate) fn set_deposit_terms(&self, terms: &Terms) -> Result<()> {
        let path = self.root.join(DEPOSIT_FILE);
        match File::open(&path) {
            Ok(file) => {
                let saved: Terms = serde_json::from_reader(file)?;
                ensure!(saved == *terms, "this wallet already serves another deposit");
                Ok(())
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {
                persist(&path, &serde_json::to_vec(terms)?)
            }
            Err(error) => Err(error).context("load the deposit terms"),
        }
    }

    pub(crate) fn save(&self, request: &LocalRequest) -> Result<()> {
        let id = request.transaction_id.to_string();
        let bytes = Zeroizing::new(serde_json::to_vec(request)?);
        persist(&self.jobs.join(format!("{id}.json")), &bytes)
    }

    pub(crate) fn get(&self, id: &str) -> Result<LocalRequest> {
        ensure!(valid_id(id), "expected a lowercase 64-character request ID");
        let bytes = fs::read(self.jobs.join(format!("{id}.json")))
            .map(Zeroizing::new)
            .context("local request was not found")?;
        let prepared: LocalRequest = serde_json::from_slice(&bytes)?;
        ensure!(
            prepared.transaction_id.to_string() == id,
            "local request ID does not match the file"
        );
        Ok(prepared)
    }

    /// Sets aside a signed request the network refused: it no longer holds its inputs nor its
    /// preparation key, and stays on disk, with its secret, until its retention ends.
    pub(crate) fn set_aside(&self, id: &str) -> Result<()> {
        ensure!(valid_id(id), "expected a lowercase 64-character request ID");
        let refused = self.jobs.join(REFUSED_DIR);
        DirBuilder::new().recursive(true).create(&refused)?;
        fs::rename(self.jobs.join(format!("{id}.json")), refused.join(format!("{id}.json")))?;
        Ok(())
    }

    /// Inputs of the recently signed requests. Also drops the requests past their retention.
    pub(crate) fn reserved(&self, network: &str) -> Result<Outpoints> {
        prune(&self.jobs, RETENTION);
        prune(&self.jobs.join(REFUSED_DIR), RETENTION);
        let mut reserved = Outpoints::new();
        for entry in fs::read_dir(&self.jobs)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| valid_id(id))
            else {
                continue;
            };
            // An age that cannot be read keeps the reservation.
            if age(&entry.path()).is_some_and(|age| age > RESERVATION) {
                continue;
            }
            // A file that is not a request must not stop every request. Reserving less is safe:
            // the network refuses an input spent twice.
            let Ok(prepared) = self.get(id) else { continue };
            if prepared.network == network {
                reserved.extend(prepared.transaction.inputs.iter().map(|i| {
                    (
                        i.previous_outpoint.transaction_id,
                        i.previous_outpoint.index,
                    )
                }));
            }
        }
        Ok(reserved)
    }

    pub(crate) fn prepared(&self, key: &str) -> Result<Option<LocalRequest>> {
        for entry in fs::read_dir(&self.jobs)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| valid_id(id))
            else {
                continue;
            };
            // Past its retention a request is gone, whether or not its file was removed yet.
            if age(&entry.path()).is_some_and(|age| age > RETENTION) {
                continue;
            }
            // Missing a saved request here would sign and pay a second one for the same key: only
            // a file that is plainly not a request is passed over, never one that failed to open.
            let bytes = match fs::read(entry.path()) {
                Ok(bytes) => Zeroizing::new(bytes),
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => return Err(error).context("read a saved request"),
            };
            let Ok(saved) = serde_json::from_slice::<LocalRequest>(&bytes) else { continue };
            if saved.transaction_id.to_string() != id {
                continue;
            }
            if saved.prepare_key.as_deref() == Some(key) {
                return Ok(Some(saved));
            }
        }
        Ok(None)
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Writes `bytes` to `path` in one step, replacing what was there.
pub(crate) fn replace(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("missing wallet directory")?;
    let mut file = NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist(path)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

pub(crate) fn persist(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path.parent().context("missing wallet directory")?;
    let mut file = NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    file.as_file().sync_all()?;
    file.persist_noclobber(path)?;
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    #[test]
    fn old_files_stop_reserving_then_are_removed() {
        let directory = tempfile::tempdir().unwrap();
        let store = Store::open(directory.path()).unwrap();
        // Not a request at all: it must not stop the scan.
        let broken = store.jobs.join(format!("{}.json", "a".repeat(64)));
        fs::write(&broken, b"not json").unwrap();
        assert!(store.reserved("mainnet").unwrap().is_empty());
        assert!(store.prepared("any").unwrap().is_none());
        assert!(broken.exists());

        let backdate = |age: Duration| {
            let file = File::options().write(true).open(&broken).unwrap();
            file.set_modified(SystemTime::now() - age).unwrap();
        };
        backdate(RETENTION - Duration::from_secs(60));
        store.reserved("mainnet").unwrap();
        assert!(broken.exists());
        backdate(RETENTION + Duration::from_secs(60));
        store.reserved("mainnet").unwrap();
        assert!(!broken.exists());
    }
}
