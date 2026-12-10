-- Preserve financial originals; this table records only verified legacy identity.
CREATE TABLE subscription_user_customer_links (
    tenant_id TEXT NOT NULL CHECK (btrim(tenant_id) <> ''),
    user_id TEXT NOT NULL CHECK (btrim(user_id) <> ''),
    stripe_customer_id TEXT NOT NULL CHECK (btrim(stripe_customer_id) <> ''),
    imported_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (tenant_id, user_id),
    UNIQUE (tenant_id, stripe_customer_id)
);

CREATE FUNCTION preserve_subscription_user_customer_link() RETURNS TRIGGER AS $$
BEGIN
    RAISE EXCEPTION 'Legacy customer links are immutable';
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER subscription_user_customer_link_immutable
BEFORE UPDATE OR DELETE ON subscription_user_customer_links
FOR EACH ROW EXECUTE FUNCTION preserve_subscription_user_customer_link();
