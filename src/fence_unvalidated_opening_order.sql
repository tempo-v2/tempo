-- Retire only the disposable prepared head; issued Study and receipts remain.
UPDATE study_order_state SET basis=NULL,captured_revision=NULL,revision=revision+1
WHERE singleton=1 AND (basis IS NOT NULL OR captured_revision IS NOT NULL);
