# 2357 — Migrate production reel and shot in schema v5

The v1 baseline runs only for catalogs with `user_version < 1`. Task #2607 put `production_reel` and `production_shot` in that baseline, so existing catalogs skipped the additions and metadata writes and detail reads failed.

Schema v5 adds both nullable text columns in the existing migration transaction. The step tolerates a duplicate-column error independently for each column to preserve values in catalogs created after #2607. Other errors abort the transaction before the schema version advances. Catalogs upgrading from v3 also run the v4 step for `icc_profile_name`.

A test pins the frozen v1 list at 87 entries. Add future schema changes in a new `if current < N` step in `Database::initialize_conn` and bump `SCHEMA_VERSION` to `N`. Keep the v1 list and `schema.sql` frozen so fresh and existing catalogs receive changes through the same versioned steps.
