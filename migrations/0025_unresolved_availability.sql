-- 0025: why an unresolved attachment has no stored content, where the archive
-- knows more than the parser's reason (draft: in the repository, NOT applied to
-- the production database).
--
-- The reason column stays as the parser wrote it: the collector compares it on
-- a re-read of the same message version. This column only chooses the label the
-- Web shows. A newer message version replaces the rows, so it starts empty.
-- Roles that already read the table read the column; no grant changes here.
ALTER TABLE message_unresolved_files ADD COLUMN availability text
    CHECK (availability IN ('free_plan_hidden', 'quarantined'));
