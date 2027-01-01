//! Who may upload at the same time.
//!
//! An upload in progress holds a thread, a staging file and a few megabytes, so
//! their number is limited. The limit is shared fairly: no account can take all
//! the slots, and Drop links, which anybody can use who has the address, get a
//! small part of them however many links there are.

use std::collections::HashMap;
use std::sync::{Arc, Weak};
use std::time::Duration;

use parking_lot::Mutex;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::api_error::{ApiError, ApiResult};
use crate::auth::Principal;

/// Uploads in progress, over everybody.
const SLOTS: usize = 64;
/// The most one account may have. What is over waits for the account's own.
const SLOTS_PER_ACCOUNT: usize = 32;
/// The most all Drop links may have together, and one of them.
const SLOTS_FOR_DROPS: usize = 16;
const SLOTS_PER_DROP: usize = 8;
/// How long an upload waits for a slot before it is told to come back.
const WAIT: Duration = Duration::from_secs(60);

pub struct Uploads {
    all: Arc<Semaphore>,
    drops: Arc<Semaphore>,
    /// Slots of each account and link that is uploading or waiting to.
    sources: Mutex<HashMap<String, Weak<Semaphore>>>,
}

/// Lets one upload run for as long as it is held.
pub struct UploadSlot {
    _permits: Vec<OwnedSemaphorePermit>,
}

impl Default for Uploads {
    fn default() -> Self {
        Uploads {
            all: Arc::new(Semaphore::new(SLOTS)),
            drops: Arc::new(Semaphore::new(SLOTS_FOR_DROPS)),
            sources: Mutex::default(),
        }
    }
}

impl Uploads {
    pub async fn admit(&self, principal: &Principal) -> ApiResult<UploadSlot> {
        // A token without an account acts for the whole node and shares one
        // set of slots with the others like it.
        let source = match principal.account_id.as_deref() {
            Some(account) => format!("account/{account}"),
            None => "node".to_string(),
        };
        let own = self.source(source, SLOTS_PER_ACCOUNT);
        self.acquire([own, self.all.clone()]).await
    }

    pub async fn admit_drop(&self, token_id: &str) -> ApiResult<UploadSlot> {
        let own = self.source(format!("drop/{token_id}"), SLOTS_PER_DROP);
        self.acquire([own, self.drops.clone(), self.all.clone()])
            .await
    }

    fn source(&self, key: String, slots: usize) -> Arc<Semaphore> {
        let mut sources = self.sources.lock();
        if let Some(found) = sources.get(&key).and_then(Weak::upgrade) {
            return found;
        }
        // Permits keep theirs alive, so these belong to nobody any more.
        sources.retain(|_, source| source.strong_count() > 0);
        let created = Arc::new(Semaphore::new(slots));
        sources.insert(key, Arc::downgrade(&created));
        created
    }

    /// The narrowest first: whoever waits for their own slots must not hold one
    /// that others could use.
    async fn acquire(
        &self,
        limits: impl IntoIterator<Item = Arc<Semaphore>>,
    ) -> ApiResult<UploadSlot> {
        let permits = tokio::time::timeout(WAIT, async {
            let mut permits = Vec::new();
            for limit in limits {
                permits.push(limit.acquire_owned().await?);
            }
            Ok::<_, tokio::sync::AcquireError>(permits)
        })
        .await
        .map_err(|_| ApiError::busy("too many uploads at once"))?
        .map_err(|_| ApiError::engine_unusable())?;
        Ok(UploadSlot { _permits: permits })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(id: &str) -> Principal {
        Principal {
            account_id: Some(id.to_string()),
            username: id.to_string(),
            role: "member".to_string(),
            scopes: Vec::new(),
            must_change_password: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn nobody_can_take_every_slot() {
        let uploads = Uploads::default();
        let mut held = Vec::new();
        for _ in 0..SLOTS_PER_ACCOUNT {
            held.push(uploads.admit(&account("a")).await.unwrap());
        }
        let refused = uploads.admit(&account("a")).await.err().unwrap();
        assert_eq!(refused.kind, "busy");

        for link in ["x", "y"] {
            for _ in 0..SLOTS_PER_DROP {
                held.push(uploads.admit_drop(link).await.unwrap());
            }
            assert!(uploads.admit_drop(link).await.is_err());
        }
        assert!(uploads.admit_drop("z").await.is_err());

        // None of them waited: there was room all along.
        let began = tokio::time::Instant::now();
        held.push(uploads.admit(&account("b")).await.unwrap());
        assert!(began.elapsed().is_zero());

        held.clear();
        held.push(uploads.admit(&account("a")).await.unwrap());
        held.push(uploads.admit_drop("z").await.unwrap());
        assert_eq!(uploads.sources.lock().len(), 2, "the others are forgotten");
    }
}
