import { captureFocus, captureRenderScope } from "../rendering.js";
import { attr, observable, WebUIElement } from "@microsoft/webui-framework";
import {
  enabledHeaderFields,
  formatHeaderText,
  HeaderValidationError,
  mergeHeaderDraftRows,
  parseHeaderText,
  validateHeaderDraftRows,
  type HeaderDraftRow,
  type HeaderField,
} from "./headers.js";

export { HeaderValidationError, type HeaderField } from "./headers.js";

export type HeaderConstraint = (fields: HeaderField[]) => void;

export interface HeaderChangeDetail {
  value: string;
  valid: boolean;
  error: string;
  headers: HeaderField[] | null;
}

/** Preserve row boundaries even when a partial row is not valid bulk text. */
export interface HeaderDraft {
  value: string;
  mode: "rows" | "text";
  rows: HeaderDraftRow[];
  customError: string;
}

interface HeaderRow extends HeaderDraftRow {
  id: string;
  number: number;
  nameId: string;
  valueId: string;
  enabledId: string;
  enabled: boolean;
  nameInvalid: boolean;
  valueInvalid: boolean;
  locked: boolean;
  byteMode: boolean;
  editValue: string;
  valueLabel: string;
  byteActionLabel: string;
}

let editorSequence = 0;

function lockedHeaderKey({ name, value, valueHex }: HeaderField): string {
  const bytes =
    valueHex === undefined
      ? Array.from(new TextEncoder().encode(value), (byte) =>
          byte.toString(16).padStart(2, "0"),
        ).join("")
      : valueHex.replace(/\s/g, "").toLowerCase();
  return `${name}:${bytes}`;
}

/** A lossless ordered header draft with structured and bulk text editing. */
export class HeaderEditor extends WebUIElement {
  @attr label = "Headers";
  @attr({ attribute: "readonly", mode: "boolean" }) readOnly = false;
  @attr({ mode: "boolean" }) disabled = false;
  /** Opt in only when the owning workspace retains HeaderDraft metadata. */
  @attr({ attribute: "allow-disable", mode: "boolean" }) allowDisable = false;
  @attr({ attribute: "allow-bytes", mode: "boolean" }) allowBytes = false;
  @attr({ attribute: "maxlength" }) maxLength = "";
  @observable headerEditorRows: HeaderRow[] = [];
  @observable headerEditorMode = "rows";
  @observable headerEditorText = "";
  @observable headerEditorError = "";
  @observable headerEditorInvalid = false;
  @observable headerEditorErrorId = "";
  @observable headerEditorCanUndo = false;
  @observable headerEditorSuggestionsId = "";
  rawInput!: HTMLTextAreaElement;
  addButton!: HTMLButtonElement;
  modeButton!: HTMLButtonElement;
  private readonly editorId = `header-editor-${++editorSequence}`;
  private rowSequence = 0;
  private ready = false;
  private draft = "";
  private customError = "";
  private constraint: HeaderConstraint | null = null;
  private pendingDraft: HeaderDraft | null = null;
  private suppliedDraft: HeaderDraft | null = null;
  private removed: { row: HeaderRow; index: number } | null = null;

  get value(): string {
    return this.draft;
  }

  set value(value: string) {
    if (value === this.draft) {
      return;
    }
    this.replaceValue(value);
  }

  set draftState(draft: HeaderDraft | null) {
    if (draft && this.suppliedDraft !== draft) {
      this.suppliedDraft = draft;
      this.restoreDraft(draft);
    }
  }

  set headerConstraint(constraint: HeaderConstraint | null) {
    this.constraint = constraint;
    if (this.ready) {
      this.validate();
    }
  }

  /** Authoritative load/reset; unlike a binding echo, equal text replaces row boundaries. */
  async replaceValue(value: string): Promise<void> {
    const focus = captureFocus(this);
    this.draft = value;
    this.pendingDraft = null;
    if (this.ready) {
      const root = this.getRootNode() as Document | ShadowRoot,
        active = root.activeElement;
      const focusedRow = this.headerEditorRows.findIndex(
        (row) =>
          row.nameId === active?.id || row.valueId === active?.id || row.enabledId === active?.id,
      );
      const focusedValue =
        focusedRow >= 0 && this.headerEditorRows[focusedRow]!.valueId === active?.id;
      const focusedEnabled =
        focusedRow >= 0 && this.headerEditorRows[focusedRow]!.enabledId === active?.id;
      this.loadDraft();
      if (focusedRow >= 0 && active) {
        const current = this.renderScope();
        await this.$whenRendered();
        if (!current() || active.isConnected || !focus()) {
          return;
        }
        if (this.headerEditorMode === "text") {
          this.rawInput.focus({ preventScroll: true });
        } else {
          const row = this.headerEditorRows[Math.min(focusedRow, this.headerEditorRows.length - 1)];
          if (row) {
            root
              .getElementById(
                focusedEnabled ? row.enabledId : focusedValue ? row.valueId : row.nameId,
              )
              ?.focus({ preventScroll: true });
          } else {
            (this.readOnly ? this.modeButton : this.addButton).focus({ preventScroll: true });
          }
        }
      }
    }
  }

  protected hydratedCallback(): void {
    this.ready = true;
    this.headerEditorSuggestionsId = `${this.editorId}-suggestions`;
    this.headerEditorErrorId = `${this.editorId}-error`;
    if (this.pendingDraft) {
      this.restoreDraft(this.pendingDraft);
    } else {
      this.loadDraft();
    }
  }

  private row(header: HeaderDraftRow): HeaderRow {
    const id = `${this.editorId}-row-${++this.rowSequence}`;
    return {
      ...header,
      enabled: header.enabled !== false,
      id,
      number: 0,
      nameId: `${id}-name`,
      valueId: `${id}-value`,
      enabledId: `${id}-enabled`,
      nameInvalid: false,
      valueInvalid: false,
      locked: header.locked === true,
      byteMode: header.valueHex !== undefined,
      editValue: header.valueHex ?? header.value,
      valueLabel: "",
      byteActionLabel: "",
    };
  }

  private loadDraft(): void {
    this.headerEditorText = this.draft;
    this.removed = null;
    this.headerEditorCanUndo = false;
    this.customError = "";
    this.headerEditorRows = [];
    try {
      this.headerEditorRows = parseHeaderText(this.draft, this.allowBytes).map((header) =>
        this.row(header),
      );
    } catch {
      this.headerEditorMode = "text";
    }
    this.validate();
  }

  private fields(): HeaderField[] {
    return enabledHeaderFields(this.headerEditorRows);
  }

  private draftRows(): HeaderDraftRow[] {
    return this.headerEditorRows.map(({ name, value, valueHex, enabled, locked }) => ({
      name,
      value,
      ...(valueHex === undefined ? {} : { valueHex }),
      ...(enabled ? {} : { enabled: false }),
      ...(locked ? { locked: true } : {}),
    }));
  }

  captureDraft(): HeaderDraft {
    if (this.pendingDraft) {
      return {
        ...this.pendingDraft,
        rows: this.pendingDraft.rows.map((header) => ({ ...header })),
      };
    }
    return {
      value: this.draft,
      mode: this.headerEditorMode === "text" ? "text" : "rows",
      rows: this.draftRows(),
      customError: this.customError,
    };
  }

  /** Restore without reparsing malformed rows into different, valid headers. */
  restoreDraft(draft: HeaderDraft): void {
    if (!this.ready) {
      this.pendingDraft = {
        ...draft,
        rows: draft.rows.map((header) => ({ ...header })),
      };
      this.draft = draft.value;
      return;
    }
    this.pendingDraft = null;
    this.draft = draft.value;
    this.customError = draft.customError;
    this.headerEditorMode = draft.mode;
    this.headerEditorText = draft.value;
    this.headerEditorRows = draft.rows.map((header) => this.row(header));
    this.removed = null;
    this.headerEditorCanUndo = false;
    this.validate();
  }

  getHeaders(): HeaderField[] {
    const limit = Number(this.maxLength);
    if (limit > 0 && this.draft.length > limit) {
      throw new HeaderValidationError(
        `Headers exceed the ${limit.toLocaleString()} character limit.`,
        1,
      );
    }
    const headers =
      this.headerEditorMode === "text"
        ? parseHeaderText(this.draft, this.allowBytes)
        : this.fields();
    if (this.headerEditorMode !== "text") {
      validateHeaderDraftRows(this.headerEditorRows);
    }
    if (this.customError) {
      throw new HeaderValidationError(this.customError, 1);
    }
    this.constraint?.(headers);
    return headers;
  }

  /** Parent-specific constraints appear beside the same editing surface. */
  setCustomValidity(message: string): void {
    this.customError = message;
    if (this.ready) {
      this.validate();
    }
  }

  private validate(): HeaderChangeDetail {
    let headers: HeaderField[] | null = null;
    let invalid: HeaderValidationError | null = null;
    try {
      headers = this.getHeaders();
    } catch (error) {
      if (!(error instanceof HeaderValidationError)) {
        throw error;
      }
      invalid = error;
    }
    this.headerEditorError = invalid?.message ?? "";
    this.headerEditorInvalid = invalid !== null;
    this.headerEditorRows = this.headerEditorRows.map((row, index) => ({
      ...row,
      number: index + 1,
      nameInvalid: invalid?.line === index + 1 && invalid.field === "name",
      valueInvalid: invalid?.line === index + 1 && invalid.field === "value",
      byteMode: row.valueHex !== undefined,
      editValue: row.valueHex ?? row.value,
      valueLabel: `Header value ${index + 1}${row.valueHex === undefined ? "" : " hex bytes"}`,
      byteActionLabel: `Edit header ${index + 1} as ${row.valueHex === undefined ? "hex" : "text"}`,
    }));
    return {
      value: this.draft,
      valid: invalid === null,
      error: this.headerEditorError,
      headers,
    };
  }

  checkValidity(): boolean {
    return this.validate().valid;
  }

  private renderScope(): () => boolean {
    return captureRenderScope(this, () => [
      this.headerEditorRows,
      this.headerEditorMode,
      this.draft,
      this.disabled,
      this.readOnly,
    ]);
  }

  async reportValidity(): Promise<boolean> {
    const focus = captureFocus(this);
    const result = this.validate();
    if (result.valid) {
      return true;
    }
    const current = this.renderScope();
    await this.$whenRendered();
    if (!current() || !focus()) {
      return false;
    }
    if (this.headerEditorMode === "text") {
      this.focusRawError();
    } else {
      const invalid = this.headerEditorRows.find((row) => row.nameInvalid || row.valueInvalid);
      if (invalid) {
        this.focusField(invalid.valueInvalid ? invalid.valueId : invalid.nameId);
      } else {
        this.addButton.focus();
      }
    }
    return false;
  }

  private focusField(id: string): void {
    const root = this.getRootNode() as Document | ShadowRoot;
    (root.getElementById(id) as HTMLElement | null)?.focus();
  }

  private focusRawError(): void {
    this.rawInput.focus();
    try {
      parseHeaderText(this.draft, this.allowBytes);
    } catch (error) {
      if (error instanceof HeaderValidationError) {
        const lines = this.draft.split("\n");
        const start = lines
          .slice(0, error.line - 1)
          .reduce((length, line) => length + line.length + 1, 0);
        this.rawInput.setSelectionRange(start, start + (lines[error.line - 1]?.length ?? 0));
      }
    }
  }

  editRow(id: string, field: "name" | "value", event: Event): void {
    if (this.readOnly || this.disabled) {
      return;
    }
    const value = (event.target as HTMLInputElement | HTMLTextAreaElement).value;
    this.headerEditorRows = this.headerEditorRows.map((row) => {
      if (row.id !== id || row.locked) {
        return row;
      }
      return field === "value" && row.byteMode
        ? { ...row, valueHex: value }
        : { ...row, [field]: value };
    });
    this.changed(formatHeaderText(this.fields()));
  }

  editText(event: Event): void {
    if (!this.readOnly && !this.disabled) {
      this.removed = null;
      this.headerEditorCanUndo = false;
      this.changed((event.target as HTMLTextAreaElement).value);
    }
  }

  toggleHeader(id: string, event: Event): void {
    if (!this.allowDisable || this.readOnly || this.disabled) {
      return;
    }
    const enabled = (event.target as HTMLInputElement).checked;
    this.headerEditorRows = this.headerEditorRows.map((row) =>
      row.id === id ? { ...row, enabled } : row,
    );
    this.changed(formatHeaderText(this.fields()));
  }

  private changed(value: string): void {
    this.draft = value;
    this.headerEditorText = value;
    this.customError = "";
    this.$emit("header-change", this.validate());
  }

  toggleBytes(id: string): void {
    const row = this.headerEditorRows.find((candidate) => candidate.id === id);
    if (!this.allowBytes || this.readOnly || this.disabled || !row || row.locked) {
      return;
    }
    let replacement: HeaderField;
    try {
      validateHeaderDraftRows([row]);
      if (row.valueHex === undefined) {
        const valueHex = Array.from(new TextEncoder().encode(row.value), (byte) =>
          byte.toString(16).padStart(2, "0"),
        ).join(" ");
        replacement = { name: row.name, value: "", valueHex };
      } else {
        const bytes = (row.valueHex.replace(/\s/g, "").match(/../g) ?? []).map((value) =>
          Number.parseInt(value, 16),
        );
        const value = new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(
          Uint8Array.from(bytes),
        );
        replacement = { name: row.name, value };
      }
    } catch {
      this.headerEditorError = "This value cannot be switched without losing bytes.";
      return;
    }
    this.headerEditorRows = this.headerEditorRows.map((entry) => {
      if (entry.id !== id) {
        return entry;
      }
      const { valueHex: _valueHex, ...rest } = entry;
      return { ...rest, ...replacement };
    });
    this.changed(formatHeaderText(this.fields()));
  }

  async addHeader(): Promise<void> {
    const focus = captureFocus(this);
    if (this.readOnly || this.disabled) {
      return;
    }
    const row = this.row({ name: "", value: "" });
    this.headerEditorRows = [...this.headerEditorRows, row];
    this.changed(formatHeaderText(this.fields()));
    const current = this.renderScope();
    await this.$whenRendered();
    if (!current() || !focus()) {
      return;
    }
    this.focusField(row.nameId);
  }

  async removeHeader(id: string): Promise<void> {
    const focus = captureFocus(this);
    if (this.readOnly || this.disabled) {
      return;
    }
    const index = this.headerEditorRows.findIndex((row) => row.id === id);
    const row = this.headerEditorRows[index];
    if (!row || row.locked) {
      return;
    }
    this.removed = { row, index };
    this.headerEditorCanUndo = true;
    this.headerEditorRows = this.headerEditorRows.filter((item) => item.id !== id);
    this.changed(formatHeaderText(this.fields()));
    const current = this.renderScope();
    await this.$whenRendered();
    if (!current() || !focus()) {
      return;
    }
    const next = this.headerEditorRows[Math.min(index, this.headerEditorRows.length - 1)];
    if (next) {
      this.focusField(next.nameId);
    } else {
      this.addButton.focus();
    }
  }

  async undoRemove(): Promise<void> {
    const focus = captureFocus(this);
    if (!this.removed || this.readOnly || this.disabled) {
      return;
    }
    const { row, index } = this.removed;
    const rows = [...this.headerEditorRows];
    rows.splice(index, 0, row);
    this.headerEditorRows = rows;
    this.removed = null;
    this.headerEditorCanUndo = false;
    this.changed(formatHeaderText(this.fields()));
    const current = this.renderScope();
    await this.$whenRendered();
    if (!current() || !focus()) {
      return;
    }
    this.focusField(row.nameId);
  }

  async toggleMode(): Promise<void> {
    const focus = captureFocus(this);
    if (this.disabled) {
      return;
    }
    if (this.headerEditorMode === "rows") {
      try {
        validateHeaderDraftRows(this.headerEditorRows);
      } catch {
        await this.reportValidity();
        return;
      }
      this.headerEditorMode = "text";
      this.validate();
      this.$emit("header-view-change", this.captureDraft());
      const current = this.renderScope();
      await this.$whenRendered();
      if (!current() || !focus()) {
        return;
      }
      this.rawInput.focus();
      return;
    }
    try {
      const headers = parseHeaderText(this.draft, this.allowBytes);
      this.constraint?.(headers);
      const locked = new Map<string, number>();
      for (const row of this.headerEditorRows) {
        if (row.locked) {
          const key = lockedHeaderKey(row);
          locked.set(key, (locked.get(key) ?? 0) + 1);
        }
      }
      this.headerEditorRows = mergeHeaderDraftRows(this.draftRows(), headers).map((header) => {
        const key = locked.size ? lockedHeaderKey(header) : "";
        const remaining = locked.get(key) ?? 0;
        if (remaining) {
          locked.set(key, remaining - 1);
        }
        return this.row({ ...header, locked: remaining > 0 });
      });
    } catch {
      await this.reportValidity();
      return;
    }
    this.headerEditorMode = "rows";
    this.validate();
    this.$emit("header-view-change", this.captureDraft());
    const current = this.renderScope();
    await this.$whenRendered();
    if (!current() || !focus()) {
      return;
    }
    const first = this.headerEditorRows[0];
    if (first) {
      this.focusField(first.nameId);
    } else {
      (this.readOnly ? this.modeButton : this.addButton).focus();
    }
  }

  maxLengthChanged(): void {
    if (this.ready) {
      this.validate();
    }
  }

  preventValueNewline(event: KeyboardEvent): void {
    if (event.key === "Enter") {
      event.preventDefault();
    }
  }

  stopNative(event: Event): void {
    event.stopPropagation();
  }
}

HeaderEditor.define("header-editor");
