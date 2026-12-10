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
