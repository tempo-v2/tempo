-- Retire prepared orders whose passes may reference earlier consumed entries.
-- Issued passes, accepted work and Learning remain authoritative.
UPDATE study_order_state SET basis=NULL,captured_revision=NULL,revision=revision+1
WHERE singleton=1 AND authored_prefix_ready=1 AND (basis IS NOT NULL OR captured_revision IS NOT NULL);
