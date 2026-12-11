import React from "react";
import { TempoDataTable } from "./tempo_data_table.jsx";

const columns = {
  line: { label: "Saved line", compare: (a, b) => a.name.localeCompare(b.name), render: line => line.name },
  before: { label: "Before", render: line => line.before },
  after: { label: "After", render: line => <>
    {line.after ?? "Archived without an active continuation."}
    {line.stopped_at && <div>{line.stopped_at}</div>}
  </> },
};

export function ReplacementImpact({ impact, columnOrder = ["line", "before", "after"], sortable = true }) {
  return <TempoDataTable label="Affected saved lines" rows={impact} rowKey={line => line.id}
    columnOrder={columnOrder} columns={columns} sortable={sortable} maxRows={20} />;
}
