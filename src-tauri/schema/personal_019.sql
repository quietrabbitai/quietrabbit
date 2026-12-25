-- personal_019.sql
--
-- items.id=973 (decisions.id=1012): the mark on a saved fact.
-- NULL = never asked (the fact is judged each time it is used,
-- conductor/privacy/high_risk.rs), 1 = this computer only, 0 = the user said it
-- is ordinary. A mark of 1 never goes down: "It isn't one" and "Allow again"
-- write a new row. A new row for the same (entity, field) inherits 1 unless it
-- states 0, which only those two paths and a copy of their rows do.
-- 018 belongs to items.id=1051 and must reach a database before this file does.
--
-- SCHEMA AUTHORING RULE (migrations.rs): no semicolons inside string literals.

ALTER TABLE entity_facts ADD COLUMN restricted INTEGER CHECK (restricted IN (0, 1));

CREATE TRIGGER IF NOT EXISTS trg_entity_facts_mark_stays
BEFORE UPDATE OF restricted ON entity_facts
WHEN OLD.restricted = 1 AND NEW.restricted IS NOT 1
BEGIN
    SELECT RAISE(ABORT, 'entity_facts.restricted never goes down (items.id=973)');
END;

CREATE TRIGGER IF NOT EXISTS trg_entity_facts_mark_inherited
AFTER INSERT ON entity_facts
WHEN NEW.restricted IS NULL
    AND (SELECT restricted FROM entity_facts
          WHERE field_name = NEW.field_name AND entity_id IS NEW.entity_id AND rowid <> NEW.rowid
          ORDER BY rowid DESC LIMIT 1) = 1
BEGIN
    UPDATE entity_facts SET restricted = 1 WHERE rowid = NEW.rowid;
END;

-- A value changed in place (a merge of duplicates) is judged again.
CREATE TRIGGER IF NOT EXISTS trg_entity_facts_mark_new_value
AFTER UPDATE OF field_value ON entity_facts
WHEN NEW.restricted = 0 AND NEW.field_value IS NOT OLD.field_value
BEGIN
    UPDATE entity_facts SET restricted = NULL WHERE rowid = NEW.rowid;
END;

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (19, datetime('now'),
    'items.id=973 (decisions.id=1012): entity_facts.restricted, the this-computer-only mark');
