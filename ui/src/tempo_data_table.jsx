import React, { useState } from "react";

// columns maps stable IDs to { label, render(row), compare?(a, b) }.
// columnOrder lists visible IDs in display order. sortBy is null (source order)
// or { column, direction: "ascending" | "descending" }. The caller owns it.
export function TempoDataTable({ label, rows, rowKey, columns, columnOrder, sortBy = null,
  onSortChange, maxRows }) {
  if (!Number.isSafeInteger(maxRows) || maxRows < 1) throw new RangeError("maxRows must be a positive integer");
  if (!Array.isArray(columnOrder) || !columnOrder.length || new Set(columnOrder).size !== columnOrder.length ||
      [...columnOrder].some(id => typeof id !== "string" || !Object.hasOwn(columns, id))) throw new Error("Invalid visible columns");
  if (sortBy !== null && (!columnOrder.includes(sortBy.column) || !columns[sortBy.column].compare ||
      !["ascending", "descending"].includes(sortBy.direction))) throw new Error("Invalid sort");
  const ordered = sortBy ? [...rows].sort((a, b) => columns[sortBy.column].compare(a, b) *
    (sortBy.direction === "ascending" ? 1 : -1)) : rows;
  const basis = JSON.stringify([sortBy?.column, sortBy?.direction, maxRows]);
  const [cursor, setCursor] = useState({ basis, page: 0 });
  if (basis !== cursor.basis) setCursor({ basis, page: 0 });
  const setPage = page => setCursor({ basis, page });
  const pages = Math.max(1, Math.ceil(ordered.length / maxRows));
  const page = Math.min(cursor.basis === basis ? cursor.page : 0, pages - 1);
  return <div className="tempo-data-table">
    <table aria-label={label}><thead><tr>{columnOrder.map(id => {
      const column = columns[id];
      const direction = sortBy?.column === id ? sortBy.direction : undefined;
      return <th key={id} scope="col" aria-sort={direction}>{column.compare && onSortChange
        ? <button type="button" onClick={() => onSortChange({ column: id,
          direction: direction === "ascending" ? "descending" : "ascending" })}>
          {column.label}<span aria-hidden="true">{direction === "ascending" ? " ↑" : direction ? " ↓" : " ↕"}</span>
        </button> : column.label}</th>;
    })}</tr></thead><tbody>{ordered.slice(page * maxRows, (page + 1) * maxRows).map(row =>
      <tr key={rowKey(row)}>{columnOrder.map(id => <td key={id}>{columns[id].render(row)}</td>)}</tr>
    )}</tbody></table>
    {pages > 1 && <nav aria-label={label + " pages"}>
      <button type="button" disabled={!page} onClick={() => setPage(page - 1)}>Previous</button>
      <span aria-live="polite"> Page {page + 1} of {pages} </span>
      <button type="button" disabled={page + 1 === pages} onClick={() => setPage(page + 1)}>Next</button>
    </nav>}
  </div>;
}
