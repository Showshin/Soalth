import { invoke } from "@tauri-apps/api/core";

export const studio = <T = any>(op: string, id = "", v: unknown = null) =>
  invoke<T>("studio", { op, id, v });

export const task = <T = any>(op: string, id = "", v: unknown = null) =>
  invoke<T>("operation", { op, id, v });

export const gb = (n: number) => (n / 1073741824).toFixed(2) + " GB";

export type ToastKind = "info" | "success" | "error";

export const notify = (text: unknown, kind: ToastKind = "info") =>
  window.dispatchEvent(
    new CustomEvent("feedback", { detail: { text: String(text), kind } }),
  );

export const message = (value: unknown) => notify(value, "info");

export type OperationProgress = {
  id: string;
  op: string;
  stage: string;
  percent: number | null;
  detail: string;
};

export type Preferences = {
  name?: string;
  group?: string;
  tags?: string;
  favorite?: boolean;
  automatic?: boolean;
};

export function androidVersion(api: number, apiId?: string): string {
  const map: Record<number, string> = {
    38: "18",
    37: "17",
    36: "16",
    35: "15",
    34: "14",
    33: "13",
    32: "12L",
    31: "12",
    30: "11",
    29: "10",
    28: "9",
  };
  const base = map[api];
  if (apiId && base) {
    const betaMatch = apiId.match(/^\d+(?:\.(\d+))?-beta(\d+)$/i);
    if (betaMatch) {
      const minor = betaMatch[1] && betaMatch[1] !== "0" ? `.${betaMatch[1]}` : "";
      return `Android ${base}${minor} Beta ${betaMatch[2]}`;
    }
    const minorMatch = apiId.match(/^\d+\.(\d+)$/);
    if (minorMatch && minorMatch[1] !== "0") {
      return `Android ${base}.${minorMatch[1]}`;
    }
  }
  return base ? `Android ${base}` : `API ${apiId || api}`;
}

export function tagDisplayName(tag: string): string {
  const labels: Record<string, string> = {
    google_apis: "Google APIs",
    google_apis_ps16k: "Google APIs (16 KB Page Size)",
    google_apis_playstore: "Google Play",
    google_apis_playstore_ps16k: "Google Play (16 KB Page Size)",
    google_atd: "Google APIs ATD",
    aosp_atd: "AOSP ATD",
    default: "AOSP Default",
    default_ps16k: "AOSP Default (16 KB Page Size)",
    "android-tv": "Android TV",
    "google-tv": "Google TV",
  };
  return labels[tag] ?? tag.replace(/_/g, " ");
}

export function unique(name: string, names: string[]) {
  let n = 1;
  let value = name + " (clone)";
  while (names.includes(value)) value = name + " (clone " + ++n + ")";
  return value;
}

export function parseNumericIni(val: string | undefined): number {
  if (!val) return 0;
  const m = String(val).match(/^\d+/);
  return m ? parseInt(m[0], 10) : 0;
}
