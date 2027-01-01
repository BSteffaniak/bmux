// The rows and cells of tables (HTML section 4.9): compiled by prelude.js on first use.
(function (H, env) {
  "use strict";
  const { ID, DOMException, collection, wrap } = env;
  const idsOf = (parent, ...tags) => H.children(parent).filter((id) => H.kind(id) === 1 && tags.includes(H.tag(id)));
  const first = (el, tag) => { const id = idsOf(el[ID], tag)[0]; return id === undefined ? null : wrap(id); };
  const make = (el, tag) => el.ownerDocument.createElement(tag);
  const outside = () => new DOMException("The index provided is outside the range of rows or cells.", "IndexSizeError");

  // Those in the head, then those in bodies or the table itself, then those in the foot.
  function rowIds(table) {
    const head = [], body = [], foot = [];
    for (const id of idsOf(table[ID], "thead", "tbody", "tfoot", "tr")) {
      const tag = H.tag(id);
      if (tag === "tr") body.push(id);
      else (tag === "thead" ? head : tag === "tfoot" ? foot : body).push(...idsOf(id, "tr"));
    }
    return [...head, ...body, ...foot];
  }
  const sectionRows = (section) => idsOf(section[ID], "tr");
  const cellIds = (row) => idsOf(row[ID], "td", "th");

  // A new `tag` in `parent` before the one at `index` of `ids` (-1: after the last).
  function insert(parent, ids, index, tag) {
    index = index === undefined ? -1 : index | 0;
    if (index < -1 || index > ids.length) throw outside();
    const el = make(parent, tag);
    parent.insertBefore(el, index === -1 || index === ids.length ? null : wrap(ids[index]));
    return el;
  }
  function remove(ids, index) {
    if (index === undefined) throw new TypeError("1 argument required, but only 0 present.");
    index |= 0;
    if (index < -1 || index >= ids.length) throw outside();
    if (index === -1) index = ids.length - 1;
    if (index >= 0) wrap(ids[index]).remove();
  }
  function insertRow(table, index) {
    index = index === undefined ? -1 : index | 0;
    const ids = rowIds(table);
    if (index < -1 || index > ids.length) throw outside();
    if (ids.length === 0) {
      const bodies = idsOf(table[ID], "tbody");
      const body = bodies.length ? wrap(bodies[bodies.length - 1]) : table.appendChild(make(table, "tbody"));
      return body.appendChild(make(table, "tr"));
    }
    const row = make(table, "tr");
    const last = index === -1 || index === ids.length;
    const at = wrap(ids[last ? ids.length - 1 : index]);
    at.parentNode.insertBefore(row, last ? null : at);
    return row;
  }

  const part = (table, tag) => first(table, tag);
  function setPart(table, tag, el) {
    if (el !== null && el !== undefined && el.localName !== tag) {
      throw new DOMException(`Not a ${tag} element.`, "HierarchyRequestError");
    }
    const old = part(table, tag);
    if (old) old.remove();
    if (!el) return;
    table.insertBefore(el, placeOf(table, tag));
  }
  // What a new part goes before.
  function placeOf(table, tag) {
    if (tag === "caption") return table.firstChild;
    if (tag === "tfoot") return null;
    return [...table.children].find((c) => c.localName !== "caption" && c.localName !== "colgroup") || null;
  }
  function createPart(table, tag) {
    const old = part(table, tag);
    if (old) return old;
    const el = make(table, tag);
    table.insertBefore(el, placeOf(table, tag));
    return el;
  }
  function deletePart(table, tag) { const old = part(table, tag); if (old) old.remove(); }
  const bodies = (table) => collection(() => idsOf(table[ID], "tbody"));
  function createBody(table) {
    const all = idsOf(table[ID], "tbody");
    const last = all.length ? wrap(all[all.length - 1]) : null;
    return table.insertBefore(make(table, "tbody"), last ? last.nextSibling : null);
  }

  function rowIndex(row) {
    const parent = row.parentNode;
    const table = parent && (parent.localName === "table" ? parent : parent.parentNode);
    return table && table.localName === "table" ? rowIds(table).indexOf(row[ID]) : -1;
  }
  function sectionRowIndex(row) {
    const parent = row.parentNode;
    if (!parent || !/^(table|thead|tbody|tfoot)$/.test(parent.localName || "")) return -1;
    return (parent.localName === "table" ? rowIds(parent) : sectionRows(parent)).indexOf(row[ID]);
  }
  const cellIndex = (cell) => {
    const row = cell.parentNode;
    return row && row.localName === "tr" ? cellIds(row).indexOf(cell[ID]) : -1;
  };

  return {
    rows: (table) => collection(() => rowIds(table)), insertRow, deleteRow: (table, index) => remove(rowIds(table), index),
    sectionRows: (section) => collection(() => sectionRows(section)),
    insertSectionRow: (section, index) => insert(section, sectionRows(section), index, "tr"),
    deleteSectionRow: (section, index) => remove(sectionRows(section), index),
    cells: (row) => collection(() => cellIds(row)), insertCell: (row, index) => insert(row, cellIds(row), index, "td"),
    deleteCell: (row, index) => remove(cellIds(row), index),
    part, setPart, createPart, deletePart, bodies, createBody, rowIndex, sectionRowIndex, cellIndex,
  };
})
