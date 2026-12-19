import { captureFocus, captureRenderScope } from "../rendering.js";
import { WebUIElement, attr, observable } from "@microsoft/webui-framework";
import { invoke } from "@tauri-apps/api/core";
import { describeError } from "../utilities.js";
import { decodeBytes } from "../hex-viewer/hex-formats.js";
import type { HexPreview } from "../hex-viewer/hex-viewer.js";

interface Field {
  label: string;
  value: string;
  displayValue?: string;
  displayNote?: string;
}
interface DisplayField extends Field {
  id: number;
  displayValue: string;
}
interface Certificate {
  sha256: string;
  subject: string;
  fields: Field[];
  pem: string;
  derBase64: string;
  unavailable: string;
}
interface AlpsContents {
  peerBytes: number;
  fields: Field[];
  notes: string[];
  payloadBase64: string;
}
interface Connection {
  id: string;
  title: string;
  summary?: string;
  fields: Field[];
  policyFields?: Field[];
  diagnosticFields?: Field[];
  alps?: AlpsContents | null;
  serverChain: string[];
  p256CaFingerprints?: string[];
  clientChain: string[];
  errors: string[];
}
interface Inspection {
  defaultConnectionId?: string;
  connections: Connection[];
  certificates: Certificate[];
}
interface ChainRow {
  p256Ca: boolean;
  id: string;
  label: string;
  selected: boolean;
}

export class CertificateInspector extends WebUIElement {
  @observable certificateBusy = false;
  @observable certificateInspectionEmpty = false;
  @observable certificateStatus = "";
  @observable certificateConnections: Array<{ id: string; title: string; selected: boolean }> = [];
  @observable certificateConnectionSummary = "";
  @observable certificateConnectionFields: DisplayField[] = [];
  @observable certificatePolicyFields: DisplayField[] = [];
  @observable certificateDiagnosticFields: DisplayField[] = [];
  @observable alpsRecorded = false;
  @observable alpsPeerBytes = 0;
  @observable alpsFields: DisplayField[] = [];
  @observable alpsNotes: Array<{ id: number; text: string }> = [];
  @observable alpsHex: HexPreview | null = null;
  @observable alpsHexOpen = false;
  @observable certificateErrors: Array<{ id: number; text: string }> = [];
  @observable certificateServerChain: ChainRow[] = [];
  @observable certificateClientChain: ChainRow[] = [];
  @observable certificateFields: DisplayField[] = [];
  @observable certificateSubject = "Select a certificate";
  @observable certificateUnavailable = "";
  @observable certificatePem = "";
  @observable certificateHex: HexPreview | null = null;
  @observable certificateTab = "details";
  @observable certificateHasBytes = false;
  @attr section = "all";
  @attr({ attribute: "hide-empty-status", mode: "boolean" }) hideEmptyStatus = false;
  @attr({ attribute: "has-recorded-findings", mode: "boolean" }) hasRecordedFindings = false;
  certificateRepresentation!: HTMLElement;
  private inspection: Inspection | null = null;
  private connectionId = "";
  private certificateId = "";
  private generation = 0;

  async inspect(id: string): Promise<void> {
    const generation = ++this.generation;
    this.inspection = null;
    this.connectionId = "";
    this.certificateId = "";
    this.certificateConnections = [];
    this.certificateConnectionSummary = "";
    this.certificateConnectionFields = [];
    this.certificatePolicyFields = [];
    this.certificateDiagnosticFields = [];
    this.certificateErrors = [];
    this.selectAlps(null);
    this.certificateServerChain = [];
    this.certificateClientChain = [];
    this.clearCertificate();
    this.certificateBusy = true;
    this.certificateInspectionEmpty = false;
    this.certificateStatus = "Loading recorded TLS context…";
    try {
      const inspection = await invoke<Inspection>("inspect_certificates", { id });
      if (generation !== this.generation || !this.isConnected) {
        return;
      }
      this.inspection = inspection;
      this.certificateConnections = inspection.connections.map((connection) => ({
        id: connection.id,
        title: connection.title,
        selected: false,
      }));
      const preferred =
        inspection.connections.find(
          (connection) => connection.id === inspection.defaultConnectionId,
        ) ??
        inspection.connections.find((connection) => connection.title === "Transmog → server") ??
        inspection.connections[0];
      this.selectConnection(preferred?.id ?? "");
      this.certificateInspectionEmpty = !preferred;
      this.certificateStatus = "";
    } catch (error) {
      if (generation === this.generation) {
        this.certificateStatus = describeError(error);
      }
    } finally {
      if (generation === this.generation) {
        this.certificateBusy = false;
      }
    }
  }
  changeConnection(event: Event): void {
    this.selectConnection((event.currentTarget as HTMLSelectElement).value);
  }
  selectConnection(id: string): void {
    this.connectionId = id;
    const connection = this.inspection?.connections.find((connection) => connection.id === id);
    this.certificateConnections = this.certificateConnections.map((connection) => ({
      ...connection,
      selected: connection.id === id,
    }));
    this.certificateConnectionSummary = connection?.summary ?? "";
    this.certificateConnectionFields = this.displayFields(connection?.fields ?? []);
    this.certificatePolicyFields = this.displayFields(connection?.policyFields ?? []);
    this.certificateDiagnosticFields = this.displayFields(connection?.diagnosticFields ?? []);
    this.selectAlps(connection?.alps ?? null);
    this.certificateErrors = (connection?.errors ?? []).map((text, id) => ({ id, text }));
    this.selectCertificate(connection?.serverChain[0] ?? connection?.clientChain[0] ?? "");
  }
  private selectAlps(alps: AlpsContents | null): void {
    this.alpsRecorded = !!alps;
    this.alpsPeerBytes = alps?.peerBytes ?? 0;
    this.alpsFields = this.displayFields(alps?.fields ?? []);
    this.alpsNotes = (alps?.notes ?? []).map((text, id) => ({ id, text }));
    this.alpsHex = alps?.payloadBase64
      ? {
          key: "alps:" + this.connectionId,
          bytes: decodeBytes(alps.payloadBase64),
          offset: 0,
          truncated: false,
        }
      : null;
    this.alpsHexOpen = false;
  }
  toggleAlpsHex(event: Event): void {
    this.alpsHexOpen = (event.currentTarget as HTMLDetailsElement).open;
  }
  selectCertificate(id: string): void {
    this.certificateId = id;
    const connection = this.inspection?.connections.find(
      (connection) => connection.id === this.connectionId,
    );
    const rows = (ids: string[], matches: string[] = []) =>
      ids.map((id, index) => {
        const certificate = this.inspection?.certificates.find(
          (certificate) => certificate.sha256 === id,
        );
        return {
          id,
          label:
            (index === 0 ? "Leaf · " : "Issuer · ") +
            (certificate ? this.displaySubject(certificate) : id),
          p256Ca: index > 0 && matches.includes(id),
          selected: id === this.certificateId,
        };
      });
    this.certificateServerChain = rows(
      connection?.serverChain ?? [],
      connection?.p256CaFingerprints,
    );
    this.certificateClientChain = rows(connection?.clientChain ?? []);
    const certificate = this.inspection?.certificates.find(
      (certificate) => certificate.sha256 === id,
    );
    this.clearCertificate();
    if (!certificate) {
      return;
    }
    this.certificateSubject = this.displaySubject(certificate);
    this.certificateFields = this.displayFields(certificate.fields);
    this.certificatePem = certificate.pem;
    this.certificateUnavailable = certificate.unavailable;
    this.certificateHasBytes = !!certificate.derBase64;
    this.certificateHex = certificate.derBase64
      ? {
          key: certificate.sha256,
          bytes: decodeBytes(certificate.derBase64),
          offset: 0,
          truncated: false,
        }
      : null;
  }
  private displayFields(fields: Field[]): DisplayField[] {
    return fields.map((field, id) => ({
      ...field,
      id,
      displayValue: field.displayValue ?? field.value,
    }));
  }
  private displaySubject(certificate: Certificate): string {
    return (
      certificate.fields.find((field) => field.label === "Subject")?.displayValue ??
      certificate.subject
    );
  }
  private clearCertificate(): void {
    this.certificateSubject = "No public certificate was recorded";
    this.certificateFields = [];
    this.certificatePem = "";
    this.certificateUnavailable = "";
    this.certificateHex = null;
    this.certificateHasBytes = false;
    this.certificateTab = "details";
  }
  async showTab(tab: string): Promise<void> {
    const focus = captureFocus(this);
    this.certificateTab = tab;
    const current = captureRenderScope(this, () => [this.generation, this.certificateTab]);
    await this.$whenRendered();
    if (!current() || !focus()) {
      return;
    }
    this.certificateRepresentation.scrollIntoView({ block: "nearest" });
  }
  async copyPem(): Promise<void> {
    const generation = this.generation;
    try {
      await navigator.clipboard.writeText(this.certificatePem);
      if (generation === this.generation) {
        this.certificateStatus = "Public certificate PEM copied.";
      }
    } catch (error) {
      if (generation === this.generation) {
        this.certificateStatus = describeError(error);
      }
    }
  }
  cancelInspection(): void {
    ++this.generation;
    this.certificateBusy = false;
  }
  disconnectedCallback(): void {
    this.cancelInspection();
    super.disconnectedCallback();
  }
}
CertificateInspector.define("certificate-inspector");
