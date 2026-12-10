use std::collections::HashSet;

use crate::models::Subscription;

use super::{StorageError, StorageResult};

/// An immutable payment-owned reference imported from verified legacy identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LegacyCustomerLink {
    pub tenant_id: String,
    pub user_id: String,
    pub stripe_customer_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LegacyLinkImport {
    Imported,
    Unchanged,
    Missing,
    Conflict,
}

/// Linked is an affirmative identity observation, including an empty ledger.
/// Missing and conflicting identity must never be presented as no subscription.
#[derive(Clone, Debug)]
pub enum UserSubscriptionLinkage {
    Linked(Vec<Subscription>),
    Missing,
    Conflict,
}

pub(super) fn validate_subject(tenant: &str, user: &str) -> StorageResult<()> {
    if tenant.trim().is_empty() || user.trim().is_empty() {
        return Err(StorageError::Validation(
            "tenant and verified user required".into(),
        ));
    }
    Ok(())
}

pub(super) fn validate_subscription_write(
    next: &Subscription,
    previous: Option<&Subscription>,
    links: &[LegacyCustomerLink],
) -> StorageResult<()> {
    for link in links.iter().filter(|l| l.tenant_id == next.tenant_id) {
        let belongs = |sub: &Subscription| {
            sub.user_id.as_deref() == Some(link.user_id.as_str())
                || (sub.stripe_customer_id.as_deref() == Some(link.stripe_customer_id.as_str())
                    && sub.user_id.is_none())
        };
        let wrong_user = next.stripe_customer_id.as_deref()
            == Some(link.stripe_customer_id.as_str())
            && next.user_id.as_deref().is_some_and(|u| u != link.user_id);
        if wrong_user || previous.is_some_and(|old| belongs(old) && !belongs(next)) {
            return Err(StorageError::Conflict);
        }
    }
    Ok(())
}

pub(super) fn resolve(
    tenant: &str,
    user: &str,
    subscriptions: Vec<Subscription>,
    links: &[LegacyCustomerLink],
) -> UserSubscriptionLinkage {
    let mut own = links
        .iter()
        .filter(|l| l.tenant_id == tenant && l.user_id == user);
    let link = own.next();
    if own.next().is_some() {
        return UserSubscriptionLinkage::Conflict;
    }
    let mut known = link.is_some();
    let mut seen = HashSet::new();
    let mut eligible = Vec::new();
    for sub in subscriptions.into_iter().filter(|s| s.tenant_id == tenant) {
        let canonical = sub.user_id.as_deref() == Some(user);
        let legacy = link.is_some_and(|l| {
            sub.stripe_customer_id.as_deref() == Some(l.stripe_customer_id.as_str())
        });
        if !canonical && !legacy {
            continue;
        }
        if sub.user_id.as_deref().is_some_and(|id| id != user)
            || sub.stripe_customer_id.as_deref().is_some_and(|customer| {
                links.iter().any(|l| {
                    l.tenant_id == tenant && l.stripe_customer_id == customer && l.user_id != user
                })
            })
        {
            return UserSubscriptionLinkage::Conflict;
        }
        known = true;
        if seen.insert(sub.id.clone()) {
            eligible.push(sub);
        }
    }
    if !known {
        return UserSubscriptionLinkage::Missing;
    }
    eligible.sort_by(|a, b| {
        b.created_at
            .cmp(&a.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    UserSubscriptionLinkage::Linked(eligible)
}

#[cfg(test)]
pub(crate) fn sample_subscription(user: Option<&str>) -> Subscription {
    let now = chrono::Utc::now();
    serde_json::from_value(serde_json::json!({
        "id":"original-sub", "tenantId":"tenant", "productId":"product",
        "userId":user, "stripeCustomerId":"cus_original",
        "stripeSubscriptionId":"sub_original", "paymentMethod":"stripe",
        "billingPeriod":"month", "billingInterval":1, "status":"active",
        "currentPeriodStart":now-chrono::Duration::days(1),
        "currentPeriodEnd":now+chrono::Duration::days(1),
        "cancelAtPeriodEnd":false, "metadata":{"original":"retained"},
        "createdAt":now, "updatedAt":now
    }))
    .unwrap()
}
