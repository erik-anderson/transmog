export interface HeaderField {
  name: string;
  value: string;
  /** Present only for byte-aware editors; interpreted as hexadecimal on submission. */
  valueHex?: string;
}

/** Disabled rows are authored drafts, never request header fields. */
export interface HeaderDraftRow extends HeaderField {
  enabled?: boolean;
  locked?: boolean;
}

export function enabledHeaderFields(rows: readonly HeaderDraftRow[]): HeaderField[] {
  return rows
    .filter((row) => row.enabled !== false)
    .map(({ name, value, valueHex }) =>
      valueHex === undefined ? { name, value } : { name, value, valueHex },
    );
}

/** Keep disabled rows at their authored positions when enabled bulk text changes. */
export function mergeHeaderDraftRows(
  previous: readonly HeaderDraftRow[],
  enabled: readonly HeaderField[],
): HeaderDraftRow[] {
  const rows: HeaderDraftRow[] = [];
  let next = 0;
  for (const row of previous) {
    if (row.enabled === false) {
      rows.push({ ...row });
    } else if (next < enabled.length) {
      rows.push({ ...enabled[next++]! });
    }
  }
  rows.push(...enabled.slice(next).map((row) => ({ ...row })));
  return rows;
}

/** Validate enabled rows while retaining their visible row numbers in feedback. */
export function validateHeaderDraftRows(rows: readonly HeaderDraftRow[]): void {
  for (const [index, row] of rows.entries()) {
    if (row.enabled === false) {
      continue;
    }
    try {
      validateHeaderFields([row]);
    } catch (error) {
      if (error instanceof HeaderValidationError) {
        throw new HeaderValidationError(
          error.message.replace(/^Header 1:/, `Header ${index + 1}:`),
          index + 1,
          error.field,
        );
      }
      throw error;
    }
  }
}

export class HeaderValidationError extends Error {
  readonly line: number;
  readonly field: "name" | "value";

  constructor(message: string, line: number, field: "name" | "value" = "name") {
    super(message);
    this.name = "HeaderValidationError";
    this.line = line;
    this.field = field;
  }
}

/** Validate every authored row, including an empty row left by an edit. */
export function validateHeaderFields(headers: readonly HeaderField[]): void {
  for (const [index, header] of headers.entries()) {
    const row = index + 1;
    if (!header.name) {
      throw new HeaderValidationError(`Header ${row}: enter a name or remove this row.`, row);
    }
    if (!/^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/.test(header.name)) {
      throw new HeaderValidationError(
        `Header ${row}: names must use HTTP token characters, without spaces or a colon.`,
        row,
      );
    }
    if (header.valueHex !== undefined) {
      const compact = header.valueHex.replace(/\s/g, "");
      if (!/^(?:[a-f\d]{2})*$/i.test(compact)) {
        throw new HeaderValidationError(
          `Header ${row}: enter complete hexadecimal byte pairs.`,
          row,
          "value",
        );
      }
      if (
        (compact.match(/../g) ?? []).some((part) => {
          const byte = Number.parseInt(part, 16);
          return (byte < 32 && byte !== 9) || byte === 127;
        })
      ) {
        throw new HeaderValidationError(
          `Header ${row}: the value contains a forbidden control byte.`,
          row,
          "value",
        );
      }
    }
    if (!header.value.isWellFormed()) {
      throw new HeaderValidationError(
        `Header ${row}: the value contains an unpaired Unicode surrogate.`,
        row,
        "value",
      );
    }
    // eslint-disable-next-line no-control-regex -- HTTP values allow tab but not other control bytes.
    if (/[\x00-\x08\x0a-\x1f\x7f]/.test(header.value)) {
      throw new HeaderValidationError(
        `Header ${row}: the value contains a newline or another invalid control character.`,
        row,
        "value",
      );
    }
  }
}

/** Parse bulk text without dropping malformed nonempty lines or merging duplicates. */
export function parseHeaderText(text: string, allowBytes = false): HeaderField[] {
  const headers: HeaderField[] = [];
  for (const [index, line] of text.split(/\r?\n/).entries()) {
    if (/^[ \t]*$/.test(line)) {
      continue;
    }
    const separator = line.indexOf(":");
    if (separator <= 0) {
      throw new HeaderValidationError(`Line ${index + 1}: use Name: value.`, index + 1);
    }
    const name = line.slice(0, separator);
    const rawValue = line.slice(separator + 1);
    const header: HeaderField =
      allowBytes && rawValue.startsWith(":")
        ? { name, value: "", valueHex: rawValue.slice(1).replace(/^ /, "") }
        : {
            name,
            // The first space is the conventional Name: value separator. Preserve
            // additional whitespace in the authored value, including trailing tabs.
            value: rawValue.replace(/^ /, ""),
          };
    try {
      validateHeaderFields([header]);
    } catch (error) {
      if (error instanceof HeaderValidationError) {
        throw new HeaderValidationError(
          error.message.replace(/^Header 1:/, `Line ${index + 1}:`),
          index + 1,
          error.field,
        );
      }
      throw error;
    }
    headers.push(header);
  }
  return headers;
}

export function formatHeaderText(headers: readonly HeaderField[]): string {
  return headers
    .map((header) =>
      header.valueHex === undefined
        ? `${header.name}: ${header.value}`
        : `${header.name}:: ${header.valueHex.replace(/\r\n?|\n/g, " ")}`,
    )
    .join("\n");
}
