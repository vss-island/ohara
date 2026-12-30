-- Hunks whose row in `hunk_vector_i8` is still missing.
--
-- An ohara process older than V10 that was already running during the
-- upgrade keeps writing hunks without the 8-bit copy, and would leave them
-- out of vector search for good. The triggers run for its writes too: every
-- new hunk is listed here until its copy exists. Current versions write both
-- in one transaction, so for them the table stays empty. Vector search adds
-- the missing copies before it scans.
CREATE TABLE hunk_vector_pending (
    hunk_id INTEGER PRIMARY KEY REFERENCES hunk(id) ON DELETE CASCADE
);

CREATE TRIGGER hunk_vector_pending_add AFTER INSERT ON hunk BEGIN
    INSERT OR IGNORE INTO hunk_vector_pending (hunk_id) VALUES (new.id);
END;

CREATE TRIGGER hunk_vector_pending_done AFTER INSERT ON hunk_vector_i8 BEGIN
    DELETE FROM hunk_vector_pending WHERE hunk_id = new.hunk_id;
END;

-- Hunks already missed between V10 and this version.
INSERT INTO hunk_vector_pending (hunk_id)
  SELECT id FROM hunk WHERE id NOT IN (SELECT hunk_id FROM hunk_vector_i8);
