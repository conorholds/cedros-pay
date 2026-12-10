use super::InMemoryStore;
use crate::storage::{
    user_subscriptions::{resolve, validate_subject},
    LegacyCustomerLink, LegacyLinkImport, StorageError, StorageResult, UserSubscriptionLinkage,
};

impl InMemoryStore {
    /// Test/development equivalent of a verified native legacy import.
    /// The caller must establish the exact legacy tuple; no inference is made.
    pub fn import_legacy_user_customer_link(
        &self,
        tenant: &str,
        user: &str,
        customer: &str,
    ) -> StorageResult<LegacyLinkImport> {
        validate_subject(tenant, user)?;
        if customer.trim().is_empty() {
            return Err(StorageError::Validation("legacy customer required".into()));
        }
        let mut links = self.legacy_customer_links.lock();
        let subscriptions = self.subscriptions.lock();
        if links.values().any(|l| {
            l.tenant_id == tenant
                && (l.user_id == user || l.stripe_customer_id == customer)
                && (l.user_id != user || l.stripe_customer_id != customer)
        }) || subscriptions.values().any(|s| {
            s.tenant_id == tenant
                && s.stripe_customer_id.as_deref() == Some(customer)
                && s.user_id.as_deref().is_some_and(|id| id != user)
        }) {
            return Ok(LegacyLinkImport::Conflict);
        }
        let key = (tenant.to_owned(), user.to_owned());
        if links.contains_key(&key) {
            return Ok(LegacyLinkImport::Unchanged);
        }
        links.insert(
            key,
            LegacyCustomerLink {
                tenant_id: tenant.into(),
                user_id: user.into(),
                stripe_customer_id: customer.into(),
            },
        );
        Ok(LegacyLinkImport::Imported)
    }

    pub(super) fn user_subscription_linkage(
        &self,
        tenant: &str,
        user: &str,
    ) -> StorageResult<UserSubscriptionLinkage> {
        validate_subject(tenant, user)?;
        let links = self.legacy_customer_links.lock();
        let subscriptions = self.subscriptions.lock();
        Ok(resolve(
            tenant,
            user,
            subscriptions.values().cloned().collect(),
            &links.values().cloned().collect::<Vec<_>>(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{user_subscriptions::sample_subscription, Store};

    #[tokio::test]
    async fn import_and_writer_refuse_incompatible_second_operation_in_either_order() {
        for import_first in [true, false] {
            let store = InMemoryStore::new();
            let original = sample_subscription(None);
            store.save_subscription(original.clone()).await.unwrap();
            let mut conflicting = sample_subscription(Some("other-user"));
            conflicting.id = "conflicting-sub".into();
            let handle = tokio::runtime::Handle::current();
            std::thread::scope(|scope| {
                // Park the first operation after it has acquired the common
                // links mutex but before it can touch subscription originals.
                let originals = store.subscriptions.lock();
                let first = scope.spawn(|| {
                    if import_first {
                        assert_eq!(
                            store
                                .import_legacy_user_customer_link("tenant", "user", "cus_original")
                                .unwrap(),
                            LegacyLinkImport::Imported
                        );
                    } else {
                        handle
                            .block_on(store.save_subscription(conflicting.clone()))
                            .unwrap();
                    }
                });
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                while store.legacy_customer_links.try_lock().is_some() {
                    assert!(
                        std::time::Instant::now() < deadline,
                        "first operation never acquired identity lock"
                    );
                    std::thread::yield_now();
                }
                let second = scope.spawn(|| {
                    if import_first {
                        assert!(matches!(
                            handle.block_on(store.save_subscription(conflicting.clone())),
                            Err(StorageError::Conflict)
                        ));
                    } else {
                        assert_eq!(
                            store
                                .import_legacy_user_customer_link("tenant", "user", "cus_original")
                                .unwrap(),
                            LegacyLinkImport::Conflict
                        );
                    }
                });
                drop(originals);
                first.join().unwrap();
                second.join().unwrap();
            });
            if import_first {
                assert!(store
                    .get_subscription("tenant", "conflicting-sub")
                    .await
                    .unwrap()
                    .is_none());
                assert_eq!(
                    store
                        .import_legacy_user_customer_link("tenant", "user", "cus_original")
                        .unwrap(),
                    LegacyLinkImport::Unchanged
                );
            } else {
                assert!(store.legacy_customer_links.lock().is_empty());
            }
            assert_eq!(
                serde_json::to_value(original).unwrap(),
                serde_json::to_value(
                    store
                        .get_subscription("tenant", "original-sub")
                        .await
                        .unwrap()
                        .unwrap()
                )
                .unwrap()
            );
        }
    }
}
