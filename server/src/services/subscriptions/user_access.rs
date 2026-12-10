use super::{
    ChronoDuration, ServiceError, ServiceResult, Store, Subscription, SubscriptionService, Utc,
};
use crate::storage::UserSubscriptionLinkage;

#[derive(Clone, Debug)]
pub enum UserSubscriptionAccess {
    Granted(Subscription),
    LinkedNoAccess,
    LinkageMissing,
    LinkageConflict,
}

impl<S: Store> SubscriptionService<S> {
    /// The caller supplies the server-verified canonical Login subject.
    /// Missing/conflicting linkage is not evidence that the person must buy.
    pub async fn has_access_by_user_id(
        &self,
        tenant_id: &str,
        verified_user_id: &str,
        product_id: &str,
    ) -> ServiceResult<UserSubscriptionAccess> {
        let linkage = self
            .store
            .get_user_subscription_linkage(tenant_id, verified_user_id)
            .await
            .map_err(|e| ServiceError::Internal(e.to_string()))?;
        let subscriptions = match linkage {
            UserSubscriptionLinkage::Missing => return Ok(UserSubscriptionAccess::LinkageMissing),
            UserSubscriptionLinkage::Conflict => {
                return Ok(UserSubscriptionAccess::LinkageConflict)
            }
            UserSubscriptionLinkage::Linked(subscriptions) => subscriptions,
        };
        let now = Utc::now();
        let grace = ChronoDuration::hours(self.grace_period_hours());
        for sub in subscriptions {
            if sub.tenant_id != tenant_id
                || sub
                    .user_id
                    .as_deref()
                    .is_some_and(|user| user != verified_user_id)
            {
                return Ok(UserSubscriptionAccess::LinkageConflict);
            }
            if sub.product_id == product_id && self.subscription_has_access(&sub, now, grace) {
                return Ok(UserSubscriptionAccess::Granted(sub));
            }
        }
        Ok(UserSubscriptionAccess::LinkedNoAccess)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::{Config, SchemaMapping},
        models::PaymentMethod,
        storage::{
            sample_subscription, CacheConfig, CachedStore, InMemoryStore, LegacyLinkImport,
            PostgresStore,
        },
        webhooks::NoopNotifier,
    };
    use std::sync::Arc;

    fn service<S: Store>(store: Arc<S>) -> SubscriptionService<S> {
        SubscriptionService::new(Arc::new(Config::default()), store, Arc::new(NoopNotifier))
    }

    #[tokio::test]
    async fn canonical_identity_preserves_four_outcomes_and_tenant_isolation() {
        let store = Arc::new(InMemoryStore::new());
        let service = service(store.clone());
        assert!(matches!(
            service
                .has_access_by_user_id("tenant", "user", "product")
                .await
                .unwrap(),
            UserSubscriptionAccess::LinkageMissing
        ));
        let original = sample_subscription(Some("user"));
        let bytes = serde_json::to_value(&original).unwrap();
        store.save_subscription(original).await.unwrap();
        assert!(matches!(
            service
                .has_access_by_user_id("tenant", "user", "product")
                .await
                .unwrap(),
            UserSubscriptionAccess::Granted(_)
        ));
        assert!(matches!(
            service
                .has_access_by_user_id("tenant", "user", "other-product")
                .await
                .unwrap(),
            UserSubscriptionAccess::LinkedNoAccess
        ));
        for (tenant, user) in [("other-tenant", "user"), ("tenant", "other-user")] {
            assert!(matches!(
                service
                    .has_access_by_user_id(tenant, user, "product")
                    .await
                    .unwrap(),
                UserSubscriptionAccess::LinkageMissing
            ));
        }
        assert_eq!(
            bytes,
            serde_json::to_value(
                store
                    .get_subscription("tenant", "original-sub")
                    .await
                    .unwrap()
                    .unwrap()
            )
            .unwrap()
        );
        let mut ordinary_update = store
            .get_subscription("tenant", "original-sub")
            .await
            .unwrap()
            .unwrap();
        ordinary_update.status = crate::models::SubscriptionStatus::Cancelled;
        store.save_subscription(ordinary_update).await.unwrap();
        // Cancellation preserves already-paid access through the period end.
        assert!(matches!(
            service
                .has_access_by_user_id("tenant", "user", "product")
                .await
                .unwrap(),
            UserSubscriptionAccess::Granted(_)
        ));
        store
            .update_subscription_status(
                "tenant",
                "original-sub",
                crate::models::SubscriptionStatus::Expired,
            )
            .await
            .unwrap();
        assert!(matches!(
            service
                .has_access_by_user_id("tenant", "user", "product")
                .await
                .unwrap(),
            UserSubscriptionAccess::LinkedNoAccess
        ));
    }

    #[tokio::test]
    async fn legacy_link_is_immutable_replay_safe_and_conflict_is_not_no_access() {
        let store = Arc::new(InMemoryStore::new());
        let service = service(store.clone());
        assert_eq!(
            store
                .import_legacy_user_customer_link("tenant", "user", "cus_original")
                .unwrap(),
            LegacyLinkImport::Imported
        );
        assert_eq!(
            store
                .import_legacy_user_customer_link("tenant", "user", "cus_original")
                .unwrap(),
            LegacyLinkImport::Unchanged
        );
        assert!(matches!(
            service
                .has_access_by_user_id("tenant", "user", "product")
                .await
                .unwrap(),
            UserSubscriptionAccess::LinkedNoAccess
        ));
        let original = sample_subscription(None);
        let bytes = serde_json::to_value(&original).unwrap();
        store.save_subscription(original).await.unwrap();
        assert!(matches!(
            service
                .has_access_by_user_id("tenant", "user", "product")
                .await
                .unwrap(),
            UserSubscriptionAccess::Granted(_)
        ));
        for (user, customer) in [("other-user", "cus_original"), ("user", "cus_other")] {
            assert_eq!(
                store
                    .import_legacy_user_customer_link("tenant", user, customer)
                    .unwrap(),
                LegacyLinkImport::Conflict
            );
        }
        assert_eq!(
            bytes,
            serde_json::to_value(
                store
                    .get_subscription("tenant", "original-sub")
                    .await
                    .unwrap()
                    .unwrap()
            )
            .unwrap()
        );
        let mut conflict = sample_subscription(Some("other-user"));
        conflict.id = "conflicting-original".into();
        assert!(matches!(
            store.save_subscription(conflict).await,
            Err(crate::storage::StorageError::Conflict)
        ));
        assert!(matches!(
            service
                .has_access_by_user_id("tenant", "user", "product")
                .await
                .unwrap(),
            UserSubscriptionAccess::Granted(_)
        ));
        assert_eq!(
            store
                .import_legacy_user_customer_link("tenant", "user", "cus_original")
                .unwrap(),
            LegacyLinkImport::Unchanged
        );
        assert!(matches!(
            service
                .has_access_by_user_id("tenant", "other-user", "product")
                .await
                .unwrap(),
            UserSubscriptionAccess::LinkageMissing
        ));
        let mut remap = store
            .get_subscription("tenant", "original-sub")
            .await
            .unwrap()
            .unwrap();
        remap.stripe_customer_id = Some("cus_reassigned".into());
        assert!(matches!(
            store.save_subscription(remap).await,
            Err(crate::storage::StorageError::Conflict)
        ));
        assert_eq!(
            bytes,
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

    #[tokio::test]
    async fn cache_observes_status_changes_and_refuses_identity_conflicts() {
        let inner = Arc::new(InMemoryStore::new());
        let service = service(Arc::new(CachedStore::new(
            inner.clone(),
            CacheConfig::default(),
        )));
        inner
            .save_subscription(sample_subscription(Some("user")))
            .await
            .unwrap();
        assert!(matches!(
            service
                .has_access_by_user_id("tenant", "user", "product")
                .await
                .unwrap(),
            UserSubscriptionAccess::Granted(_)
        ));
        let mut replacement = sample_subscription(Some("other-user"));
        replacement.id = "other-record".into();
        inner.save_subscription(replacement).await.unwrap();
        inner
            .import_legacy_user_customer_link("tenant", "other-user", "cus_other")
            .unwrap();
        // A customer reference can no longer be imported for the wrong user.
        assert_eq!(
            inner
                .import_legacy_user_customer_link("tenant", "user", "cus_original")
                .unwrap(),
            LegacyLinkImport::Conflict
        );
        // Exercise an immutable link followed by a conflicting ledger observation.
        inner
            .import_legacy_user_customer_link("tenant", "user", "cus_linked")
            .unwrap();
        let mut conflict = sample_subscription(Some("other-user"));
        conflict.id = "new-conflict".into();
        conflict.stripe_customer_id = Some("cus_linked".into());
        assert!(matches!(
            inner.save_subscription(conflict).await,
            Err(crate::storage::StorageError::Conflict)
        ));
        assert!(matches!(
            service
                .has_access_by_user_id("tenant", "user", "product")
                .await
                .unwrap(),
            UserSubscriptionAccess::Granted(_)
        ));
        inner
            .update_subscription_status(
                "tenant",
                "original-sub",
                crate::models::SubscriptionStatus::Cancelled,
            )
            .await
            .unwrap();
        assert!(matches!(
            service
                .has_access_by_user_id("tenant", "user", "product")
                .await
                .unwrap(),
            UserSubscriptionAccess::Granted(_)
        ));
        inner
            .update_subscription_status(
                "tenant",
                "original-sub",
                crate::models::SubscriptionStatus::Expired,
            )
            .await
            .unwrap();
        assert!(matches!(
            service
                .has_access_by_user_id("tenant", "user", "product")
                .await
                .unwrap(),
            UserSubscriptionAccess::LinkedNoAccess
        ));
    }

    #[tokio::test]
    async fn canonical_lookup_reuses_payment_method_grace_rules() {
        for method in [
            PaymentMethod::Stripe,
            PaymentMethod::X402,
            PaymentMethod::Credits,
        ] {
            let store = Arc::new(InMemoryStore::new());
            let service = service(store.clone());
            let mut sub = sample_subscription(Some("user"));
            sub.payment_method = method.clone();
            sub.current_period_end = Utc::now() - ChronoDuration::minutes(1);
            sub.wallet = Some("verified-wallet".into());
            store.save_subscription(sub).await.unwrap();
            let existing = if matches!(method, PaymentMethod::Stripe) {
                service
                    .has_access_by_stripe_customer_id("tenant", "cus_original", "product")
                    .await
                    .unwrap()
                    .0
            } else {
                service
                    .has_access("tenant", "verified-wallet", "product")
                    .await
                    .unwrap()
                    .0
            };
            let canonical = matches!(
                service
                    .has_access_by_user_id("tenant", "user", "product")
                    .await
                    .unwrap(),
                UserSubscriptionAccess::Granted(_)
            );
            assert_eq!(canonical, existing);
        }
    }

    #[tokio::test]
    async fn closed_backend_is_an_error_not_missing_or_no_access() {
        let pool = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://unused:unused@127.0.0.1:1/unused")
            .unwrap();
        pool.close().await;
        let service = service(Arc::new(PostgresStore::from_pool(
            pool,
            SchemaMapping::default(),
        )));
        assert!(service
            .has_access_by_user_id("tenant", "user", "product")
            .await
            .is_err());
    }
}
