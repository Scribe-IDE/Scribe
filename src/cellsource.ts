// A notebook as one Python document for the language server: code and figure cells one after
// another, a blank line between them, text cells left out. IPython magics and shell escapes
// (`%matplotlib`, `!pip`) aren't Python, so they become comments of the same length and every
// column stays where it is. Pure: no DOM, no editor.

export interface CellSource { cell_type: string; source: string; }

export interface CellDocument {
  text: string;
  /** For each cell, the 0-based line where it starts in `text`; -1 for text cells. */
  starts: number[];
  /** For each cell, how many lines it has (0 for text cells). */
  lengths: number[];
}

const MAGIC = /^(\s*)[%!]/;

export function cellDocument(cells: CellSource[]): CellDocument {
  const parts: string[] = [];
  const starts: number[] = [];
  const lengths: number[] = [];
  let line = 0;
  for (const cell of cells) {
    if (cell.cell_type === "markdown") {
      starts.push(-1);
      lengths.push(0);
      continue;
    }
    const lines = cell.source.split("\n").map((l) => l.replace(MAGIC, "$1#"));
    starts.push(line);
    lengths.push(lines.length);
    parts.push(lines.join("\n"));
    line += lines.length + 1; // the blank line after it
  }
  return { text: parts.join("\n\n") + "\n", starts, lengths };
}

/** The cell holding a 0-based line of the document, and the line within that cell; null for the
 *  blank lines between cells. */
export function cellAt(doc: CellDocument, line: number): { cell: number; line: number } | null {
  for (let i = 0; i < doc.starts.length; i++) {
    const start = doc.starts[i];
    if (start >= 0 && line >= start && line < start + doc.lengths[i]) return { cell: i, line: line - start };
  }
  return null;
}
