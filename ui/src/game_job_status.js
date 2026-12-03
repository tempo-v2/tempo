const statuses = new Set(["queued", "running", "done", "failed"]);
const counters = ["added", "existing", "rejected", "found"];

export function decodeGameJobs(reply) {
  const incomplete = "Tempo returned incomplete game job status.";
  if (!Array.isArray(reply)) throw new Error(incomplete);
  const ids = new Set();
  for (const job of reply) {
    if (!job || !Number.isSafeInteger(job.id) || job.id < 1 || ids.has(job.id) ||
        typeof job.provider !== "string" || !job.provider ||
        typeof job.operation !== "string" || !job.operation ||
        !statuses.has(job.status) ||
        counters.some(key => !Number.isSafeInteger(job[key]) || job[key] < 0) ||
        (job.error != null && typeof job.error !== "string")) {
      throw new Error(incomplete);
    }
    ids.add(job.id);
  }
  return reply;
}
