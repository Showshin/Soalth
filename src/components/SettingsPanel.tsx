import { notify, studio } from "../workspace";
import { useState, useEffect } from "react";
import { invoke } from "@tauri-apps/api/core";
import { open, confirm } from "@tauri-apps/plugin-dialog";
import { X, Check, FolderOpen, Trash2, AlertTriangle } from "lucide-react";

interface Config {
  sdk_path: string | null;
  devices_dir: string;
  api_server_port: number;
  default_headless: boolean;
  auto_start_api: boolean;
  default_api_level: number;
  default_abi: string;
  default_tag: string;
}

interface UninstallPlan {
  platform: "windows" | "macos" | "linux";
  runningDevices: number;
  androidStudioDetected: boolean;
  msiProductCode: string | null;
  items: {
    devices: {
      exists: boolean;
      path: string;
      bytes: number;
      count: number;
      avdPointers: number;
    };
    appData: {
      exists: boolean;
      paths: string[];
      bytes: number;
    };
    systemImages: {
      exists: boolean;
      path: string;
      bytes: number;
      count: number;
    };
    androidSdk: {
      exists: boolean;
      path: string;
      bytes: number;
      sharedWarning: boolean;
    };
    appUninstall: {
      available: boolean;
      method: string;
      detail: string;
    };
  };
}

interface UninstallResult {
  removed: string[];
  warnings: string[];
  launchedUninstaller: boolean;
  nextStep: string;
  exiting: boolean;
}

interface Props {
  onClose: () => void;
}

const API_LEVELS = [
  { value: 36, label: "Android 16 (API 36)" },
  { value: 35, label: "Android 15 (API 35)" },
  { value: 34, label: "Android 14 (API 34)" },
  { value: 33, label: "Android 13 (API 33)" },
  { value: 32, label: "Android 12L (API 32)" },
  { value: 31, label: "Android 12 (API 31)" },
  { value: 30, label: "Android 11 (API 30)" },
];

const ABI_OPTIONS = ["x86_64", "arm64-v8a", "x86", "armeabi-v7a"];
const TAG_OPTIONS = [
  "google_apis",
  "google_apis_playstore",
  "google_atd",
  "android-tv",
  "default",
];

function formatBytes(bytes: number): string {
  if (!bytes || bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  let value = bytes;
  let idx = 0;
  while (value >= 1024 && idx < units.length - 1) {
    value /= 1024;
    idx++;
  }
  return `${value >= 100 || idx === 0 ? value.toFixed(0) : value.toFixed(2)} ${units[idx]}`;
}

export default function SettingsPanel({ onClose }: Props) {
  const [config, setConfig] = useState<Config | null>(null);
  const [saving, setSaving] = useState(false);
  const [saved, setSaved] = useState(false);
  const [error, setError] = useState("");

  // Clean Uninstall modal state
  const [uninstallOpen, setUninstallOpen] = useState(false);
  const [planLoading, setPlanLoading] = useState(false);
  const [plan, setPlan] = useState<UninstallPlan | null>(null);
  const [planError, setPlanError] = useState("");
  const [cleaning, setCleaning] = useState(false);
  const [cleanResult, setCleanResult] = useState<UninstallResult | null>(null);

  const [optStop, setOptStop] = useState(true);
  const [optDevices, setOptDevices] = useState(true);
  const [optAppData, setOptAppData] = useState(true);
  const [optImages, setOptImages] = useState(true);
  const [optSdk, setOptSdk] = useState(true);
  const [optApp, setOptApp] = useState(true);

  useEffect(() => {
    invoke<Config>("get_config")
      .then(setConfig)
      .catch((e) => setError(String(e)));
  }, []);

  const applyPlanDefaults = (p: UninstallPlan) => {
    setOptStop(true);
    setOptDevices(true);
    setOptAppData(true);
    setOptImages(p.items.systemImages.exists);
    setOptSdk(p.items.androidSdk.exists && !p.androidStudioDetected);
    setOptApp(p.items.appUninstall.available);
  };

  const openUninstallModal = async () => {
    setUninstallOpen(true);
    setPlanLoading(true);
    setPlanError("");
    setCleanResult(null);
    try {
      const p = await studio<UninstallPlan>("uninstall_plan");
      setPlan(p);
      applyPlanDefaults(p);
    } catch (e) {
      setPlanError(String(e));
    } finally {
      setPlanLoading(false);
    }
  };

  const handleSelectAll = () => {
    if (!plan) return;
    setOptStop(true);
    setOptDevices(true);
    setOptAppData(true);
    setOptImages(plan.items.systemImages.exists);
    setOptSdk(plan.items.androidSdk.exists);
    setOptApp(plan.items.appUninstall.available);
  };

  const estimatedBytes = plan
    ? (optDevices ? plan.items.devices.bytes : 0) +
      (optAppData ? plan.items.appData.bytes : 0) +
      (optSdk
        ? plan.items.androidSdk.bytes
        : optImages
          ? plan.items.systemImages.bytes
          : 0)
    : 0;

  const nothingSelected =
    !optStop && !optDevices && !optAppData && !optImages && !optSdk && !optApp;

  const handleRunUninstall = async () => {
    if (!plan || cleaning || nothingSelected) return;
    const summaryParts: string[] = [];
    if (optDevices) summaryParts.push("Soalth virtual devices");
    if (optAppData) summaryParts.push("Soalth settings & cache");
    if (optSdk) summaryParts.push("the entire Android SDK");
    else if (optImages) summaryParts.push("cached Android system images");
    if (optApp) summaryParts.push("the Soalth application");

    const promptText =
      summaryParts.length > 0
        ? `Permanently remove ${summaryParts.join(", ")}? This cannot be undone.`
        : "Stop all running emulators and ADB?";

    if (!(await confirm(promptText))) return;

    setCleaning(true);
    setPlanError("");
    try {
      const res = await studio<UninstallResult>("clean_uninstall", "", {
        stopEmulators: optStop,
        removeDevices: optDevices,
        removeAppData: optAppData,
        removeSystemImages: optImages || optSdk,
        removeAndroidSdk: optSdk,
        uninstallApp: optApp,
      });
      setCleanResult(res);
      if (res.launchedUninstaller) {
        notify("Windows Installer opened to finish uninstall", "success");
      } else {
        notify("Cleanup completed", "success");
      }
      if (!res.exiting) {
        studio<UninstallPlan>("uninstall_plan")
          .then(setPlan)
          .catch(() => {});
      }
    } catch (e) {
      setPlanError(String(e));
    } finally {
      setCleaning(false);
    }
  };

  const handleSave = async () => {
    if (!config) return;
    setSaving(true);
    setError("");
    try {
      await invoke("update_config", {
        sdkPath: config.sdk_path || "",
        devicesDir: config.devices_dir,
        apiServerPort: config.api_server_port,
        defaultHeadless: config.default_headless,
        autoStartApi: config.auto_start_api,
        defaultApiLevel: config.default_api_level,
        defaultAbi: config.default_abi,
        defaultTag: config.default_tag,
      });
      setSaved(true);
      notify("Settings saved", "success");
      setTimeout(() => setSaved(false), 2000);
    } catch (e) {
      setError(String(e));
    } finally {
      setSaving(false);
    }
  };

  const handleBrowseSdk = async () => {
    try {
      const path = await open({
        directory: true,
        title: "Select Android SDK Folder",
      });
      if (path && config) {
        setConfig({ ...config, sdk_path: path as string });
      }
    } catch (e) {
      setError(String(e));
    }
  };

  return (
    <div
      className="settings-overlay"
      onClick={(e) => {
        if (e.target === e.currentTarget && !cleaning) onClose();
      }}
    >
      <div className="settings-panel">
        <div className="settings-header">
          <h2>{"Settings"}</h2>
          <button
            className="settings-close-btn"
            onClick={onClose}
            aria-label="Close settings"
          >
            <X />
          </button>
        </div>

        <div className="settings-body">
          {!config ? (
            <div className="status-msg">
              <span className="spinner" /> {"Loading…"}
            </div>
          ) : (
            <>
              {error && <div className="error-msg">{error}</div>}

              <div className="settings-group">
                <div className="settings-group-title">Android SDK</div>
                <div className="settings-field">
                  <label>{"SDK Path"}</label>
                  <div className="settings-field-row">
                    <input
                      type="text"
                      value={config.sdk_path || ""}
                      onChange={(e) =>
                        setConfig({
                          ...config,
                          sdk_path: e.target.value || null,
                        })
                      }
                      placeholder="Auto-detected (ANDROID_HOME)"
                    />
                    <button
                      className="btn-secondary"
                      onClick={handleBrowseSdk}
                    >
                      <FolderOpen /> {"Browse"}
                    </button>
                  </div>
                  <span className="settings-hint">
                    {"Leave empty for auto-detection"}
                  </span>
                </div>
              </div>

              <div className="settings-group">
                <div className="settings-group-title">
                  {"Default Device Settings"}
                </div>
                <div className="settings-field">
                  <label>{"API Level"}</label>
                  <select
                    value={config.default_api_level}
                    onChange={(e) =>
                      setConfig({
                        ...config,
                        default_api_level: parseInt(e.target.value, 10),
                      })
                    }
                  >
                    {API_LEVELS.map((l) => (
                      <option key={l.value} value={l.value}>
                        {l.label}
                      </option>
                    ))}
                  </select>
                </div>
                <div className="profile-form-row">
                  <div className="settings-field">
                    <label>ABI</label>
                    <select
                      value={config.default_abi}
                      onChange={(e) =>
                        setConfig({ ...config, default_abi: e.target.value })
                      }
                    >
                      {ABI_OPTIONS.map((a) => (
                        <option key={a} value={a}>
                          {a}
                        </option>
                      ))}
                    </select>
                  </div>
                  <div className="settings-field">
                    <label>Tag</label>
                    <select
                      value={config.default_tag}
                      onChange={(e) =>
                        setConfig({ ...config, default_tag: e.target.value })
                      }
                    >
                      {TAG_OPTIONS.map((tagOpt) => (
                        <option key={tagOpt} value={tagOpt}>
                          {tagOpt.replace(/_/g, " ")}
                        </option>
                      ))}
                    </select>
                  </div>
                </div>
              </div>

              <div className="settings-group">
                <div className="settings-group-title">Behavior</div>
                <div className="settings-field settings-field-toggle">
                  <label>Start devices headless by default</label>
                  <button
                    type="button"
                    role="switch"
                    aria-checked={config.default_headless}
                    aria-label="Start devices headless by default"
                    className={`settings-toggle ${config.default_headless ? "on" : "off"}`}
                    onClick={() =>
                      setConfig({
                        ...config,
                        default_headless: !config.default_headless,
                      })
                    }
                  />
                </div>
                <div className="settings-field settings-field-toggle">
                  <label>{"Auto-start API server"}</label>
                  <button
                    type="button"
                    role="switch"
                    aria-checked={config.auto_start_api}
                    aria-label="Auto-start API server"
                    className={`settings-toggle ${config.auto_start_api ? "on" : "off"}`}
                    onClick={() =>
                      setConfig({
                        ...config,
                        auto_start_api: !config.auto_start_api,
                      })
                    }
                  />
                </div>
              </div>

              <div className="settings-group">
                <div className="settings-group-title">{"Advanced"}</div>
                <div className="settings-field">
                  <label>{"Devices Directory"}</label>
                  <input
                    type="text"
                    value={config.devices_dir}
                    onChange={(e) =>
                      setConfig({ ...config, devices_dir: e.target.value })
                    }
                  />
                  <span className="settings-hint">
                    {"Where AVD data is stored (requires restart)"}
                  </span>
                </div>
                <div className="settings-field">
                  <label>{"API Server Port"}</label>
                  <input
                    type="number"
                    value={config.api_server_port}
                    onChange={(e) =>
                      setConfig({
                        ...config,
                        api_server_port: parseInt(e.target.value, 10) || 8080,
                      })
                    }
                    style={{ maxWidth: 140 }}
                  />
                </div>
              </div>

              <div className="settings-group settings-danger-group">
                <div className="settings-group-title">Uninstall & Clean Up</div>
                <p className="settings-hint">
                  Remove Soalth, virtual devices, cached system images,
                  registry entries, and optionally the Android SDK.
                </p>
                <button
                  type="button"
                  className="btn-secondary settings-uninstall-trigger"
                  onClick={openUninstallModal}
                >
                  <Trash2 size={13} />
                  Uninstall & Clean Up…
                </button>
              </div>
            </>
          )}
        </div>

        <div className="settings-footer">
          <div>
            {saved && (
              <span className="settings-saved">
                <Check size={14} style={{ verticalAlign: "middle" }} /> Saved
              </span>
            )}
          </div>
          <button
            className="btn-primary"
            onClick={handleSave}
            disabled={saving || !config}
          >
            {saving ? "Saving…" : "Save Settings"}
          </button>
        </div>
      </div>

      {uninstallOpen && (
        <div
          className="uninstall-backdrop"
          onClick={(e) => {
            if (e.target === e.currentTarget && !cleaning) {
              setUninstallOpen(false);
            }
          }}
        >
          <div
            className="modal uninstall-modal"
            role="dialog"
            aria-modal="true"
            aria-label="Uninstall & Clean Up"
          >
            <div className="modal-header">
              <h2>Uninstall & Clean Up</h2>
              <button
                type="button"
                className="settings-close-btn"
                onClick={() => !cleaning && setUninstallOpen(false)}
                disabled={cleaning}
                aria-label="Close uninstall dialog"
              >
                <X />
              </button>
            </div>

            <div className="modal-body">
              {planLoading ? (
                <div className="status-msg">
                  <span className="spinner" /> Scanning Soalth data & SDK…
                </div>
              ) : planError ? (
                <div className="error-msg">{planError}</div>
              ) : cleanResult ? (
                <div className="uninstall-result">
                  <div className="uninstall-result-title">
                    <Check size={15} />
                    {cleanResult.exiting
                      ? "Cleanup complete — handing off to OS uninstaller"
                      : "Selected items cleaned up"}
                  </div>
                  <ul className="uninstall-result-list">
                    {cleanResult.removed.map((line, i) => (
                      <li key={i}>{line}</li>
                    ))}
                  </ul>
                  {cleanResult.nextStep && (
                    <div className="uninstall-next-step">
                      {cleanResult.nextStep}
                    </div>
                  )}
                  {cleanResult.warnings.length > 0 && (
                    <div className="uninstall-warnings">
                      {cleanResult.warnings.map((w, i) => (
                        <div key={i}>{w}</div>
                      ))}
                    </div>
                  )}
                </div>
              ) : plan ? (
                <>
                  <div className="uninstall-toolbar">
                    <span className="uninstall-summary-size">
                      Space to free:{" "}
                      <strong>{formatBytes(estimatedBytes)}</strong>
                    </span>
                    <div className="uninstall-toolbar-links">
                      <button
                        type="button"
                        className="btn-ghost btn-sm"
                        onClick={handleSelectAll}
                        disabled={cleaning}
                      >
                        Select all
                      </button>
                      <button
                        type="button"
                        className="btn-ghost btn-sm"
                        onClick={() => applyPlanDefaults(plan)}
                        disabled={cleaning}
                      >
                        Defaults
                      </button>
                    </div>
                  </div>

                  <div className="uninstall-list">
                    <label className="uninstall-item">
                      <input
                        type="checkbox"
                        checked={optStop}
                        onChange={(e) => setOptStop(e.target.checked)}
                        disabled={cleaning}
                      />
                      <div className="uninstall-item-body">
                        <div className="uninstall-item-head">
                          <span>Stop running emulators & ADB</span>
                          <span className="uninstall-meta-pill">
                            {plan.runningDevices > 0
                              ? `${plan.runningDevices} active`
                              : "Safe"}
                          </span>
                        </div>
                        <div className="uninstall-item-desc">
                          Shuts down QEMU emulators and ADB daemon so no files
                          stay locked.
                        </div>
                      </div>
                    </label>

                    <label className="uninstall-item">
                      <input
                        type="checkbox"
                        checked={optDevices}
                        onChange={(e) => setOptDevices(e.target.checked)}
                        disabled={cleaning}
                      />
                      <div className="uninstall-item-body">
                        <div className="uninstall-item-head">
                          <span>
                            Soalth virtual devices ({plan.items.devices.count})
                          </span>
                          <span className="uninstall-size">
                            {formatBytes(plan.items.devices.bytes)}
                          </span>
                        </div>
                        <code className="uninstall-path">
                          {plan.items.devices.path}
                        </code>
                        <div className="uninstall-item-desc">
                          Deletes Soalth AVDs and{" "}
                          <code>soalth_*.ini</code> pointers only. Never touches
                          Android Studio AVDs.
                        </div>
                      </div>
                    </label>

                    <label className="uninstall-item">
                      <input
                        type="checkbox"
                        checked={optAppData}
                        onChange={(e) => setOptAppData(e.target.checked)}
                        disabled={cleaning}
                      />
                      <div className="uninstall-item-body">
                        <div className="uninstall-item-head">
                          <span>Soalth settings, profiles & cache</span>
                          <span className="uninstall-size">
                            {formatBytes(plan.items.appData.bytes)}
                          </span>
                        </div>
                        <code className="uninstall-path">
                          {plan.items.appData.paths.join(" · ")}
                        </code>
                        <div className="uninstall-item-desc">
                          Removes config, proxy presets, captures, and cached{" "}
                          <code>scrcpy-server</code>.
                        </div>
                      </div>
                    </label>

                    <label
                      className={`uninstall-item ${!plan.items.systemImages.exists ? "muted" : ""}`}
                    >
                      <input
                        type="checkbox"
                        checked={optSdk || optImages}
                        onChange={(e) => setOptImages(e.target.checked)}
                        disabled={
                          cleaning || optSdk || !plan.items.systemImages.exists
                        }
                      />
                      <div className="uninstall-item-body">
                        <div className="uninstall-item-head">
                          <span>
                            Android System Images (
                            {plan.items.systemImages.count})
                          </span>
                          <span className="uninstall-size">
                            {formatBytes(plan.items.systemImages.bytes)}
                          </span>
                        </div>
                        {plan.items.systemImages.path && (
                          <code className="uninstall-path">
                            {plan.items.systemImages.path}
                          </code>
                        )}
                        <div className="uninstall-item-desc">
                          {optSdk
                            ? "Included in Entire Android SDK removal below."
                            : "Frees gigabytes of system images while keeping ADB & Emulator tools."}
                        </div>
                      </div>
                    </label>

                    <label
                      className={`uninstall-item ${!plan.items.androidSdk.exists ? "muted" : ""}`}
                    >
                      <input
                        type="checkbox"
                        checked={optSdk}
                        onChange={(e) => {
                          const checked = e.target.checked;
                          setOptSdk(checked);
                          if (checked && plan.items.systemImages.exists) {
                            setOptImages(true);
                          }
                        }}
                        disabled={cleaning || !plan.items.androidSdk.exists}
                      />
                      <div className="uninstall-item-body">
                        <div className="uninstall-item-head">
                          <span>Entire Android SDK</span>
                          <span className="uninstall-size">
                            {formatBytes(plan.items.androidSdk.bytes)}
                          </span>
                        </div>
                        {plan.items.androidSdk.path && (
                          <code className="uninstall-path">
                            {plan.items.androidSdk.path}
                          </code>
                        )}
                        {plan.items.androidSdk.sharedWarning ? (
                          <div className="uninstall-warn-inline">
                            <AlertTriangle size={12} />
                            Android Studio detected — unchecked by default to
                            protect its shared SDK.
                          </div>
                        ) : (
                          <div className="uninstall-item-desc">
                            Removes Emulator, Platform Tools (ADB), and all SDK
                            system images.
                          </div>
                        )}
                      </div>
                    </label>

                    <label
                      className={`uninstall-item ${!plan.items.appUninstall.available ? "muted" : ""}`}
                    >
                      <input
                        type="checkbox"
                        checked={optApp}
                        onChange={(e) => setOptApp(e.target.checked)}
                        disabled={
                          cleaning || !plan.items.appUninstall.available
                        }
                      />
                      <div className="uninstall-item-body">
                        <div className="uninstall-item-head">
                          <span>Uninstall Soalth app & Registry</span>
                          <span className="uninstall-meta-pill">
                            {plan.platform === "windows"
                              ? "msiexec"
                              : plan.platform}
                          </span>
                        </div>
                        <div className="uninstall-item-desc">
                          {plan.items.appUninstall.detail}
                        </div>
                      </div>
                    </label>
                  </div>
                </>
              ) : null}
            </div>

            <div className="modal-actions">
              <button
                type="button"
                className="btn-secondary"
                onClick={() => setUninstallOpen(false)}
                disabled={cleaning}
              >
                {cleanResult ? "Close" : "Cancel"}
              </button>
              {!cleanResult && (
                <button
                  type="button"
                  className="btn-danger"
                  onClick={handleRunUninstall}
                  disabled={cleaning || planLoading || !plan || nothingSelected}
                >
                  {cleaning ? (
                    <>
                      <span className="spinner" /> Cleaning…
                    </>
                  ) : optApp ? (
                    "Clean Up & Uninstall"
                  ) : (
                    "Clean Up Selected"
                  )}
                </button>
              )}
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
