import React, { useMemo, useState } from "react";

// columns maps stable IDs to { label, render(row), compare?(a, b), rowHeader? }.
// columnOrder lists visible IDs in display order. sortBy is null (source order)
// or { column, direction: "ascending" | "descending" }. The caller owns it.
export function TempoDataTable({ label, rows, rowKey, columns, columnOrder, sortBy: controlledSort,
  onSortChange, sortable = false, maxRows, renderRowDetail }) {
  const [localSort, setLocalSort] = useState(null);
  const sortBy = controlledSort === undefined ? (sortable ? localSort : null) : controlledSort;
  const changeSort = onSortChange ?? (sortable && controlledSort === undefined ? setLocalSort : null);
  if (!Number.isSafeInteger(maxRows) || maxRows < 1) throw new RangeError("maxRows must be a positive integer");
  if (!Array.isArray(columnOrder) || !columnOrder.length || new Set(columnOrder).size !== columnOrder.length ||
      [...columnOrder].some(id => typeof id !== "string" || !Object.hasOwn(columns, id))) throw new Error("Invalid visible columns");
  if (sortBy !== null && (!columnOrder.includes(sortBy.column) || !columns[sortBy.column].compare ||
      !["ascending", "descending"].includes(sortBy.direction))) throw new Error("Invalid sort");
  const compare = sortBy ? columns[sortBy.column].compare : null;
  const direction = sortBy?.direction === "descending" ? -1 : 1;
  const ordered = useMemo(() => compare
    ? [...rows].sort((a, b) => compare(a, b) * direction) : rows, [rows, compare, direction]);
  const basis = JSON.stringify([sortBy?.column, sortBy?.direction, maxRows]);
  const [cursor, setCursor] = useState({ basis, page: 0 });
  const setPage = page => setCursor({ basis, page });
  const pages = Math.max(1, Math.ceil(ordered.length / maxRows));
  const page = Math.min(cursor.basis === basis ? cursor.page : 0, pages - 1);
  if (cursor.basis !== basis || cursor.page !== page) setCursor({ basis, page });
  return <div className="tempo-data-table">
    <div className="tempo-data-table-scroll" role="region" aria-label={label + " scroll area"} tabIndex={0}>
      <table aria-label={label}><thead><tr>{columnOrder.map(id => {
        const column = columns[id];
        const direction = sortBy?.column === id ? sortBy.direction : undefined;
        return <th key={id} scope="col" aria-sort={direction}>{column.compare && changeSort
          ? <button type="button" onClick={() => changeSort({ column: id,
            direction: direction === "ascending" ? "descending" : "ascending" })}>
            {column.label}<span aria-hidden="true">{direction === "ascending" ? " ↑" : direction ? " ↓" : " ↕"}</span>
          </button> : column.label}</th>;
      })}</tr></thead><tbody>{ordered.slice(page * maxRows, (page + 1) * maxRows).map(row => {
        const detail = renderRowDetail?.(row);
        return <React.Fragment key={rowKey(row)}>
          <tr>{columnOrder.map(id => {
            const column = columns[id];
            return column.rowHeader
              ? <th key={id} scope="row">{column.render(row)}</th>
              : <td key={id}>{column.render(row)}</td>;
          })}</tr>
          {detail != null && <tr><td colSpan={columnOrder.length}>{detail}</td></tr>}
        </React.Fragment>;
      })}</tbody></table>
    </div>
    {pages > 1 && <nav aria-label={label + " pages"}>
      <button type="button" disabled={!page} onClick={() => setPage(page - 1)}>Previous</button>
      <span aria-live="polite"> Page {page + 1} of {pages} </span>
      <button type="button" disabled={page + 1 === pages} onClick={() => setPage(page + 1)}>Next</button>
    </nav>}
  </div>;
}
