-- A changed retention target changes review availability, not the accepted
-- assessment identity. The Queue schedule version still advances on due_at.
DROP TRIGGER opening_learning_revision_update;
CREATE TRIGGER opening_learning_revision_update
AFTER UPDATE OF stability,difficulty,last_at ON learning
WHEN EXISTS(SELECT 1 FROM cards WHERE id=new.card_id AND kind='opening') BEGIN
  INSERT INTO opening_learning_revision VALUES(new.card_id,1)
  ON CONFLICT(card) DO UPDATE SET revision=revision+1;
END;
