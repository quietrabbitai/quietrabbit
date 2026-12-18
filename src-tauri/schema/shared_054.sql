-- shared_054.sql
--
-- items.id=902 rider 2 (decisions.id=941 point 9, PLAN_902 D7 A): the Focus tools
-- slot is data. A Focus lists the panels the generic Focus screen hosts for it, by
-- panel id, in order. The frontend maps each id to a component in one registry
-- (frontend/src/focusTools/), so no screen names a Focus. Tech Support's
-- collection consent and device library, mounted inside ChatPane until now, are the
-- first panel. The Notebook's full-height view (items.id=955) is meant to be the next.
--
-- SHIPPED DATA ONLY, like focus_launch_display (shared_047.sql): identical for every
-- install, no user content. NO FOREIGN KEY, for the reason shared_047 gives: most
-- built Focuses have no `focuses` row.
--
-- panel_id is NOT closed by a CHECK: the known ids live in Rust
-- (conductor::focus_display::KNOWN_TOOL_PANELS), the reader drops an id it does not
-- know, and a test pins every shipped row to that list. A new panel is then a data
-- row and a registry entry, with no table rebuild.
-- position orders the panels of one Focus, from 1.
--
-- The focus dev tool (conductor::focus_dev) does not write this table yet: it neither
-- deletes nor rewrites these rows when it re-seeds a Focus.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals or
-- comments -- parse_statements() is not a general-purpose SQL parser.

CREATE TABLE IF NOT EXISTS focus_tool_panels (
    focus_id TEXT NOT NULL,
    panel_id TEXT NOT NULL CHECK (length(panel_id) BETWEEN 1 AND 64),
    position INTEGER NOT NULL CHECK (position >= 1),
    PRIMARY KEY (focus_id, panel_id),
    UNIQUE (focus_id, position)
);

INSERT OR IGNORE INTO focus_tool_panels (focus_id, panel_id, position)
VALUES ('tech-support', 'collection_consent', 1);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (54, datetime('now'),
    'items.id=902 rider 2: focus_tool_panels, the panels the Focus tools slot hosts per Focus');
