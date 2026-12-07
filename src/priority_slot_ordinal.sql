-- Priority compares ready and waiting slots only in a published opening bank.
-- Keep this order index out of exact-card Answer and Learning writes.
CREATE INDEX daily_new_priority_ordinal
ON daily_new(day,kind,generation,ordinal,card_id)
WHERE committed=0 AND kind='opening' AND generation>0;
