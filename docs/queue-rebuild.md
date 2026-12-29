# Rebuild today's Study queue

The **Rebuild queue** action in Daily queue Settings starts an explicit Queue command. It uses today's saved allowance and the running planner. An eligible same-day opening can take an unissued new slot when it ranks higher under saved Queue policy. Prerequisites still apply. A currently focused repertoire or exact line keeps its membership. When an issued opening pass has a compatible continuation, the worker keeps its lane membership and refreshes the order.

## Operation contract

| Operation | Owner and inputs | Outcome and bounds |
| --- | --- | --- |
| Start a rebuild | Queue accepts a dataset, local Study day and 32-character hex request identity through the existing application writer. | Accept one request for the dataset at a time. Replay returns the addressed status with its original request day, alongside the current Study day used for new commands. A competing start returns a definitive busy result for the rejected identity. An addressed missing status after uncertain delivery permits only an explicit user retry with the same identity. An expired day returns an expired result. Normal writer admission applies. The request body limit is 1 KiB. |
| Read rebuild status | Queue reads the request or the active or most recent request for the current day. The UI gets the dataset from application context. | The status route uses one physical read slot and the ordinary primary-view deadline. It performs indexed reads of the receipt and dataset identity. Status reads have zero writes. |
| Prepare and publish | The existing Daily Study worker uses the published Queue lanes, saved priorities, Catalog's addressed authored routes and published availability, and the current day and Queue versions. | Reuse the 64-entry prepared order. Capture and compute within the existing 15-second per-capture and 32 MiB limits. One rebuild runs at a time with a 60-second total deadline including writer waits. Stage and retire in bounded turns with at most 128 affected rows per write. |
| Recover | Store retains the request across restart. | The worker restarts capture within the original deadline or settles the request as expired. Bounded cleanup retires settled requests older than the previous Study day. The status is distinct from Study readiness. |

The replacement opening lane has the exact number of unissued slots in the current lane. The captured authorship, slot counts and Queue versions fence publication against concurrent work. Publish the lane, order and success receipt in one transaction. Use existing membership when the candidate cannot fill exactly the existing slots the saved priority frontier has no compatible proof, or optional opening replanning reaches its capture limit. The worker can still publish a refreshed order from the ready lanes. Check elapsed and persisted deadlines and the local Study day again immediately before commit. Timeout and day rollover leave the previous publication intact. Normal mutations keep their own effects and may invalidate the candidate.

The rebuild writes Queue receipt, staging and projection state. Daily allowances, charged slots, due membership, Learning, active attempts, accepted receipts, and retry obligations are outside its write set. Next uses the usual validity checks on the currently published order. An issued answer has no dependency on a rebuild.

The Settings panel reads status on mount and return to visibility and polls while a rebuild is pending. It keeps the addressed start identity for uncertain delivery, never starts on a passive view, and uses the server stage for an accessible indeterminate progress bar.

Schema 93 adds the rebuild receipt table and one staging claim. Migration from schemas 91 and 92 preserves Study data and the existing prepared order.

## Missed tactics during preparation

For a first accepted ordinary tactic miss, Queue uses the addressed card's
availability, the attempt identity, the acceptance time and its selection
counter. It saves at most one pending obligation with a 5–20 selection
offset, preserving an existing obligation and draw. Store invalidates the
order on pending membership changes in the same transaction as Learning,
the receipt, the correction and lease settlement. Failure to invalidate
rolls everything back. Receipt replay across restart has zero new effects.

Answer reads zero prepared entries and never republishes a successor.
After correction, Next may report preparing until the ordinary worker
publishes current work. No explicit Settings rebuild is required.
