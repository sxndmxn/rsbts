-- Keep verification history independent of later catalog edits.
ALTER TABLE fixity_results ADD COLUMN observed_path TEXT;
CREATE TABLE asset_revision (
    singleton INTEGER PRIMARY KEY CHECK (singleton=1),
    revision INTEGER NOT NULL
);
INSERT INTO asset_revision VALUES (1,0);

CREATE TRIGGER asset_inserted AFTER INSERT ON assets WHEN NEW.managed=1
BEGIN UPDATE asset_revision SET revision=revision+1; END;
CREATE TRIGGER asset_removed AFTER DELETE ON assets WHEN OLD.managed=1
BEGIN UPDATE asset_revision SET revision=revision+1; END;
CREATE TRIGGER asset_changed AFTER UPDATE ON assets WHEN OLD.managed=1 OR NEW.managed=1
BEGIN UPDATE asset_revision SET revision=revision+1; END;
CREATE TRIGGER root_policy_changed AFTER UPDATE OF state,path ON library_roots
BEGIN UPDATE asset_revision SET revision=revision+1; END;

CREATE INDEX idx_item_assets_owner ON item_assets(asset_id);
CREATE INDEX idx_album_assets_owner ON album_assets(asset_id);
CREATE INDEX idx_relationships_child ON asset_relationships(child_asset_id);
CREATE UNIQUE INDEX idx_dump_claim_snapshot ON metadata_claims(entity_type,entity_id,field,source_reference)
WHERE source_kind='provider-dump' AND source_provider='discogs' AND source_reference LIKE 'snapshot:%';
