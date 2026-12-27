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

export function androidVersion(api: number): string {
  const map: Record<number, string> = {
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
  return map[api] ? `Android ${map[api]}` : `API ${api}`;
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
