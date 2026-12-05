-- Catalog publishes the source with the new card. Only Queue's addressed
-- recovery seed hydrates a hold for an existing tactic.
DROP TRIGGER prepare_tactic_source;
DROP TRIGGER prepare_card;
CREATE TRIGGER prepare_card AFTER INSERT ON cards
WHEN new.kind<>'opening' OR new.opening_retired=0 BEGIN
    INSERT INTO prepared_queue(card_id,kind,active,due_at,rank,reserved,tactic_source)
    VALUES (new.id,new.kind,NOT new.quarantined,NULL,NULL,0,
        CASE WHEN new.kind<>'tactic' THEN NULL
             WHEN new.tactic_captured=1 THEN 'captured'
             WHEN new.source_game_id IS NOT NULL AND new.source_ply IS NOT NULL THEN 'games' END);
END;
