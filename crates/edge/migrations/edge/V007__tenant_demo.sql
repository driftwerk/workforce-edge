-- Whether a tenant serves the `/demo/{agent}` test page the install offers
-- through `[demo]`. Off unless the tenant opts in; the `default` tenant, the
-- one the file belongs to, follows the file's `[demo]` and ignores it.

ALTER TABLE tenant_settings ADD COLUMN demo BOOLEAN NOT NULL DEFAULT false;
