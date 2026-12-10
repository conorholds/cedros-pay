use super::{parse_subscription, PostgresStore};
use crate::storage::{
    user_subscriptions::{resolve, validate_subject},
    LegacyCustomerLink, LegacyLinkImport, StorageError, StorageResult, UserSubscriptionLinkage,
};

fn db(error: sqlx::Error) -> StorageError {
    StorageError::internal("resolve canonical subscription identity", error)
}

pub(super) async fn lock_identities(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    tenant: &str,
    users: &[String],
    customers: &[String],
) -> StorageResult<()> {
    // READ COMMITTED gives the validation after a lock wait a fresh snapshot.
    // Refuse a caller-supplied stale snapshot instead of importing stale proof.
    let isolation: String = sqlx::query_scalar("SHOW transaction_isolation")
        .fetch_one(&mut **tx)
        .await
        .map_err(db)?;
    if isolation != "read committed" {
        return Err(StorageError::Validation(
            "identity writes require read committed".into(),
        ));
    }
    let keys: Vec<String> = users
        .iter()
        .map(|u| serde_json::json!(["pay-legacy-user", tenant, u]).to_string())
        .chain(
            customers
                .iter()
                .map(|c| serde_json::json!(["pay-legacy-customer", tenant, c]).to_string()),
        )
        .collect();
    let hashes: Vec<i64> = sqlx::query_scalar(
        "SELECT DISTINCT hashtextextended(value,0) AS hash FROM unnest($1::text[]) AS identity_key(value) ORDER BY hash"
    ).bind(keys).fetch_all(&mut **tx).await.map_err(db)?;
    for key in hashes {
        sqlx::query("SELECT pg_advisory_xact_lock($1)")
            .bind(key)
            .execute(&mut **tx)
            .await
            .map_err(db)?;
    }
    Ok(())
}

impl PostgresStore {
    /// One-time compatibility read of ONLY the original Login identity/reference.
    /// The caller supplies its server-verified Login id and server-fixed tenant.
    /// The original row is never changed; missing/conflicting proof cannot grant.
    pub async fn import_legacy_login_user_in_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        tenant: &str,
        verified_user: uuid::Uuid,
    ) -> StorageResult<LegacyLinkImport> {
        validate_subject(tenant, &verified_user.to_string())?;
        let has_original: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM pg_attribute WHERE attrelid=to_regclass('users') AND attname='stripe_customer_id' AND NOT attisdropped)"
        ).fetch_one(&mut **tx).await.map_err(db)?;
        if !has_original {
            return Ok(LegacyLinkImport::Missing);
        }
        // A row lock alone cannot exclude a duplicate inserted concurrently.
        // This one-time compatibility read holds the original table stable until
        // the caller commits the immutable Pay link in this same transaction.
        sqlx::query("LOCK TABLE users IN SHARE MODE")
            .execute(&mut **tx)
            .await
            .map_err(db)?;
        let original: Option<(uuid::Uuid, Option<String>)> =
            sqlx::query_as("SELECT id,stripe_customer_id FROM users WHERE id=$1 FOR SHARE")
                .bind(verified_user)
                .fetch_optional(&mut **tx)
                .await
                .map_err(db)?;
        let Some((subject, Some(customer))) = original else {
            return Ok(LegacyLinkImport::Missing);
        };
        if customer.trim().is_empty() {
            return Ok(LegacyLinkImport::Missing);
        }
        let duplicate: Option<uuid::Uuid> = sqlx::query_scalar(
            "SELECT id FROM users WHERE stripe_customer_id=$1 AND id<>$2 LIMIT 1 FOR SHARE",
        )
        .bind(&customer)
        .bind(subject)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?;
        if duplicate.is_some() {
            return Ok(LegacyLinkImport::Conflict);
        }
        Self::bind_legacy_customer_in_tx(tx, tenant, &subject.to_string(), &customer).await
    }

    async fn bind_legacy_customer_in_tx(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        tenant: &str,
        verified_user: &str,
        customer: &str,
    ) -> StorageResult<LegacyLinkImport> {
        validate_subject(tenant, verified_user)?;
        if customer.trim().is_empty() {
            return Err(StorageError::Validation("legacy customer required".into()));
        }
        lock_identities(tx, tenant, &[verified_user.into()], &[customer.into()]).await?;
        let links: Vec<(String, String)> = sqlx::query_as(
            "SELECT user_id,stripe_customer_id FROM subscription_user_customer_links WHERE tenant_id=$1 AND (user_id=$2 OR stripe_customer_id=$3) FOR UPDATE"
        ).bind(tenant).bind(verified_user).bind(customer).fetch_all(&mut **tx).await.map_err(db)?;
        if links
            .iter()
            .any(|(u, c)| u != verified_user || c != customer)
        {
            return Ok(LegacyLinkImport::Conflict);
        }
        let disagreement: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM subscriptions WHERE tenant_id=$1 AND stripe_customer_id=$2 AND user_id IS NOT NULL AND user_id<>$3)"
        ).bind(tenant).bind(customer).bind(verified_user).fetch_one(&mut **tx).await.map_err(db)?;
        if disagreement {
            return Ok(LegacyLinkImport::Conflict);
        }
        if !links.is_empty() {
            return Ok(LegacyLinkImport::Unchanged);
        }
        sqlx::query(
            "INSERT INTO subscription_user_customer_links (tenant_id,user_id,stripe_customer_id) VALUES ($1,$2,$3)"
        ).bind(tenant).bind(verified_user).bind(customer).execute(&mut **tx).await.map_err(db)?;
        Ok(LegacyLinkImport::Imported)
    }

    pub(super) async fn user_subscription_linkage(
        &self,
        tenant: &str,
        user: &str,
    ) -> StorageResult<UserSubscriptionLinkage> {
        validate_subject(tenant, user)?;
        let mut tx = self.pool.inner().begin().await.map_err(db)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        let rows = sqlx::query(
            "SELECT * FROM subscriptions WHERE tenant_id=$1 AND (user_id=$2 OR stripe_customer_id=(SELECT stripe_customer_id FROM subscription_user_customer_links WHERE tenant_id=$1 AND user_id=$2))"
        ).bind(tenant).bind(user).fetch_all(&mut *tx).await.map_err(db)?;
        let subscriptions = rows
            .into_iter()
            .map(parse_subscription)
            .collect::<StorageResult<Vec<_>>>()?;
        let customers: Vec<String> = subscriptions
            .iter()
            .filter_map(|s| s.stripe_customer_id.clone())
            .collect();
        let links: Vec<(String, String)> = sqlx::query_as(
            "SELECT user_id,stripe_customer_id FROM subscription_user_customer_links WHERE tenant_id=$1 AND (user_id=$2 OR stripe_customer_id=ANY($3))"
        ).bind(tenant).bind(user).bind(customers).fetch_all(&mut *tx).await.map_err(db)?;
        let links: Vec<_> = links
            .into_iter()
            .map(|(user_id, stripe_customer_id)| LegacyCustomerLink {
                tenant_id: tenant.into(),
                user_id,
                stripe_customer_id,
            })
            .collect();
        let result = resolve(tenant, user, subscriptions, &links);
        tx.commit().await.map_err(db)?;
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::SchemaMapping,
        storage::{user_subscriptions::sample_subscription, PostgresPool, Store},
    };

    #[tokio::test]
    #[ignore = "requires an allocated disposable covenant17_pay_ PostgreSQL database"]
    async fn legacy_user_link_native_transaction_preserves_originals_and_refuses_conflicts() {
        let url = std::env::var("CEDROS_PAY_TEST_DATABASE_URL")
            .expect("allocated CEDROS_PAY_TEST_DATABASE_URL required");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(4)
            .connect(&url)
            .await
            .unwrap();
        let database: String = sqlx::query_scalar("SELECT current_database()")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(
            database.starts_with("covenant17_pay_"),
            "disposable database required"
        );
        let native = PostgresPool::from_pool(pool.clone());
        native.migrate().await.unwrap();
        let store = PostgresStore::new(native, SchemaMapping::default());
        let user = uuid::Uuid::new_v4();
        // The adapter's permitted original identity read is in the same native
        // transaction as Pay's immutable import, not a caller-supplied email.
        sqlx::query("CREATE TABLE users (id UUID PRIMARY KEY,stripe_customer_id TEXT)")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO users VALUES ($1,'cus_original')")
            .bind(user)
            .execute(&pool)
            .await
            .unwrap();
        let original = sample_subscription(None);
        store.save_subscription(original).await.unwrap();
        // Compare the actual stored original, including PostgreSQL timestamp
        // precision, rather than the higher-precision in-memory seed.
        let original_bytes = serde_json::to_value(
            store
                .get_subscription("tenant", "original-sub")
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        assert!(matches!(
            store
                .get_user_subscription_linkage("tenant", &user.to_string())
                .await
                .unwrap(),
            UserSubscriptionLinkage::Missing
        ));
        let missing = uuid::Uuid::new_v4();
        sqlx::query("INSERT INTO users VALUES ($1,NULL)")
            .bind(missing)
            .execute(&pool)
            .await
            .unwrap();
        let duplicate = uuid::Uuid::new_v4();
        sqlx::query("INSERT INTO users VALUES ($1,'cus_original')")
            .bind(duplicate)
            .execute(&pool)
            .await
            .unwrap();
        let mut tx = pool.begin().await.unwrap();
        for id in [missing, uuid::Uuid::new_v4()] {
            assert_eq!(
                PostgresStore::import_legacy_login_user_in_tx(&mut tx, "tenant", id)
                    .await
                    .unwrap(),
                LegacyLinkImport::Missing
            );
        }
        assert_eq!(
            PostgresStore::import_legacy_login_user_in_tx(&mut tx, "tenant", user)
                .await
                .unwrap(),
            LegacyLinkImport::Conflict
        );
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM subscription_user_customer_links")
                .fetch_one(&mut *tx)
                .await
                .unwrap();
        assert_eq!(count, 0, "ambiguous original identity was imported");
        tx.commit().await.unwrap();
        sqlx::query("DELETE FROM users WHERE id=$1")
            .bind(duplicate)
            .execute(&pool)
            .await
            .unwrap();

        let mut tx = pool.begin().await.unwrap();
        assert_eq!(
            PostgresStore::import_legacy_login_user_in_tx(&mut tx, "tenant", user)
                .await
                .unwrap(),
            LegacyLinkImport::Imported
        );
        tx.commit().await.unwrap();
        let before: serde_json::Value = sqlx::query_scalar(
            "SELECT to_jsonb(link) FROM subscription_user_customer_links AS link",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let mut tx = pool.begin().await.unwrap();
        assert_eq!(
            PostgresStore::import_legacy_login_user_in_tx(&mut tx, "tenant", user)
                .await
                .unwrap(),
            LegacyLinkImport::Unchanged
        );
        sqlx::query("UPDATE users SET stripe_customer_id='cus_different' WHERE id=$1")
            .bind(user)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(
            PostgresStore::import_legacy_login_user_in_tx(&mut tx, "tenant", user)
                .await
                .unwrap(),
            LegacyLinkImport::Conflict
        );
        sqlx::query("INSERT INTO users VALUES ($1,'cus_original')")
            .bind(duplicate)
            .execute(&mut *tx)
            .await
            .unwrap();
        assert_eq!(
            PostgresStore::import_legacy_login_user_in_tx(&mut tx, "tenant", duplicate)
                .await
                .unwrap(),
            LegacyLinkImport::Conflict
        );
        // These edits belong only to the synthetic original-reference fixtures.
        tx.rollback().await.unwrap();
        let after: serde_json::Value = sqlx::query_scalar(
            "SELECT to_jsonb(link) FROM subscription_user_customer_links AS link",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(before, after, "replay/conflict changed immutable identity");
        assert_eq!(
            original_bytes,
            serde_json::to_value(
                store
                    .get_subscription("tenant", "original-sub")
                    .await
                    .unwrap()
                    .unwrap()
            )
            .unwrap()
        );
        assert!(
            matches!(store.get_user_subscription_linkage("tenant",&user.to_string()).await.unwrap(),
            UserSubscriptionLinkage::Linked(ref rows) if rows.len()==1)
        );
        assert!(matches!(
            store
                .get_user_subscription_linkage("other-tenant", &user.to_string())
                .await
                .unwrap(),
            UserSubscriptionLinkage::Missing
        ));
        assert!(sqlx::query(
            "UPDATE subscription_user_customer_links SET stripe_customer_id='rewrite'"
        )
        .execute(&pool)
        .await
        .is_err());
        let mut conflicting = sample_subscription(Some("other-user"));
        conflicting.id = "conflicting-original".into();
        conflicting.stripe_subscription_id = Some("sub_conflicting_original".into());
        assert!(matches!(
            store.save_subscription(conflicting).await,
            Err(StorageError::Conflict)
        ));
        assert!(matches!(
            store
                .get_user_subscription_linkage("tenant", &user.to_string())
                .await
                .unwrap(),
            UserSubscriptionLinkage::Linked(_)
        ));
        assert!(matches!(
            store
                .get_user_subscription_linkage("tenant", "other-user")
                .await
                .unwrap(),
            UserSubscriptionLinkage::Missing
        ));
        let mut remap = store
            .get_subscription("tenant", "original-sub")
            .await
            .unwrap()
            .unwrap();
        remap.stripe_customer_id = Some("cus_remapped".into());
        assert!(matches!(
            store.save_subscription(remap).await,
            Err(StorageError::Conflict)
        ));
        assert_eq!(
            original_bytes,
            serde_json::to_value(
                store
                    .get_subscription("tenant", "original-sub")
                    .await
                    .unwrap()
                    .unwrap()
            )
            .unwrap()
        );
        for import_first in [true, false] {
            assert_concurrent_identity_ordering(&pool, import_first).await;
        }
        let mut ordinary = store
            .get_subscription("tenant", "original-sub")
            .await
            .unwrap()
            .unwrap();
        ordinary.status = crate::models::SubscriptionStatus::Cancelled;
        store.save_subscription(ordinary).await.unwrap();
        assert_eq!(
            store
                .get_subscription("tenant", "original-sub")
                .await
                .unwrap()
                .unwrap()
                .status,
            crate::models::SubscriptionStatus::Cancelled
        );
        pool.close().await;
        assert!(store
            .get_user_subscription_linkage("tenant", &user.to_string())
            .await
            .is_err());
    }

    async fn wait_for_identity_waiter(pool: &sqlx::PgPool) {
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                let waiting: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM pg_stat_activity WHERE datname=current_database() AND wait_event='advisory')"
                ).fetch_one(pool).await.unwrap();
                if waiting { break; }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.expect("competing identity operation never reached its shared lock");
    }

    async fn assert_concurrent_identity_ordering(pool: &sqlx::PgPool, import_first: bool) {
        let user = uuid::Uuid::new_v4();
        let customer = format!("cus_{user}");
        sqlx::query("INSERT INTO users VALUES ($1,$2)")
            .bind(user)
            .bind(&customer)
            .execute(pool)
            .await
            .unwrap();
        let store = PostgresStore::from_pool(pool.clone(), SchemaMapping::default());
        let mut original = sample_subscription(None);
        original.id = format!("original-{user}");
        original.stripe_subscription_id = Some(format!("sub_original_{user}"));
        original.stripe_customer_id = Some(customer.clone());
        store.save_subscription(original.clone()).await.unwrap();
        let before = serde_json::to_value(
            store
                .get_subscription("tenant", &original.id)
                .await
                .unwrap()
                .unwrap(),
        )
        .unwrap();
        let mut conflicting = original.clone();
        conflicting.id = format!("conflict-{user}");
        conflicting.stripe_subscription_id = Some(format!("sub_conflict_{user}"));
        conflicting.user_id = Some(uuid::Uuid::new_v4().to_string());
        let mut first = pool.begin().await.unwrap();
        if import_first {
            assert_eq!(
                PostgresStore::import_legacy_login_user_in_tx(&mut first, "tenant", user)
                    .await
                    .unwrap(),
                LegacyLinkImport::Imported
            );
            let writer = PostgresStore::from_pool(pool.clone(), SchemaMapping::default());
            let task = tokio::spawn(async move { writer.save_subscription(conflicting).await });
            wait_for_identity_waiter(pool).await;
            first.commit().await.unwrap();
            assert!(matches!(task.await.unwrap(), Err(StorageError::Conflict)));
            assert!(store
                .get_subscription("tenant", &format!("conflict-{user}"))
                .await
                .unwrap()
                .is_none());
            let mut replay = pool.begin().await.unwrap();
            assert_eq!(
                PostgresStore::import_legacy_login_user_in_tx(&mut replay, "tenant", user)
                    .await
                    .unwrap(),
                LegacyLinkImport::Unchanged
            );
            replay.commit().await.unwrap();
        } else {
            super::super::subscriptions::save_subscription_in_tx(&mut first, conflicting)
                .await
                .unwrap();
            let other_pool = pool.clone();
            let task = tokio::spawn(async move {
                let mut tx = other_pool.begin().await.unwrap();
                let result = PostgresStore::import_legacy_login_user_in_tx(&mut tx, "tenant", user)
                    .await
                    .unwrap();
                tx.commit().await.unwrap();
                result
            });
            wait_for_identity_waiter(pool).await;
            first.commit().await.unwrap();
            assert_eq!(task.await.unwrap(), LegacyLinkImport::Conflict);
            let links: i64 = sqlx::query_scalar("SELECT count(*) FROM subscription_user_customer_links WHERE tenant_id='tenant' AND user_id=$1")
                .bind(user.to_string()).fetch_one(pool).await.unwrap();
            assert_eq!(links, 0);
            assert!(store
                .get_subscription("tenant", &format!("conflict-{user}"))
                .await
                .unwrap()
                .is_some());
        }
        assert_eq!(
            before,
            serde_json::to_value(
                store
                    .get_subscription("tenant", &original.id)
                    .await
                    .unwrap()
                    .unwrap()
            )
            .unwrap()
        );
    }
}
