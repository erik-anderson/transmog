import type { AutomationStatus, ResponseAsset } from "../models.js";

export interface PauseSavedResponseChoice {
  reference: string;
  label: string;
  unavailable: boolean;
}

export function savedResponseChoices(
  assets: ResponseAsset[],
  automation: AutomationStatus,
  limit: number,
): PauseSavedResponseChoice[] {
  const byReference = new Map(assets.map((asset) => [`${asset.id}@${asset.revision}`, asset]));
  const choices = new Map<string, PauseSavedResponseChoice>();
  const add = (reference: string | null, name: string, collection?: string): void => {
    if (!reference || choices.has(reference)) {
      return;
    }
    const asset = byReference.get(reference);
    if (!asset) {
      return;
    }
    const label = collection ? `${collection} / ${name}` : name;
    const oversize = !asset.linkedBody && asset.bodyBytes > limit;
    const detail = oversize ? " · exceeds pause limit" : asset.linkedBody ? " · linked file" : "";
    choices.set(reference, {
      reference,
      label: `${label} · ${asset.status}${detail}`,
      unavailable: oversize,
    });
  };
  for (const rule of automation.rules) {
    add(rule.request.responseAsset, rule.displayName || rule.id);
  }
  for (const collection of automation.responseSets ?? []) {
    for (const rule of collection.rules) {
      add(rule.request.responseAsset, rule.displayName || rule.id, collection.name);
    }
  }
  return [...choices.values()].sort((a, b) => a.label.localeCompare(b.label));
}
