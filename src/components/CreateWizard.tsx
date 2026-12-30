import {
  studio,
  notify,
  OperationProgress,
  androidVersion,
  tagDisplayName,
} from "../workspace";
import { confirm } from "@tauri-apps/plugin-dialog";
import { useState, useEffect, useMemo, useRef } from "react";
import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { Search, Plus, X, Check, RefreshCw } from "lucide-react";

interface SystemImage {
  api_level: number;
  api_id?: string;
  abi: string;
  tag: string;
  description: string;
  installed: boolean;
}

const imageApiId = (img: SystemImage) => img.api_id || String(img.api_level);

interface FingerprintProfile {
  name: string;
  brand: string;
  model: string;
  manufacturer: string;
  device: string;
  fingerprint: string;
  dpi: number;
  resolution_w: number;
  resolution_h: number;
  imei?: string;
  imei2?: string;
  meid?: string;
  phone_number?: string;
  sim_operator?: string;
  sim_operator_name?: string;
  sim_country?: string;
  sim_serial?: string;
}

interface CreateWizardProps {
  isOpen: boolean;
  onClose: () => void;
  onCreated: () => void;
  onRepaired: () => void;
  onSetup: () => void;
}

const STEPS = [
  "Device Profile",
  "System & Hardware",
];

export default function CreateWizard({
  isOpen,
  onClose,
  onCreated,
  onRepaired,
  onSetup,
}: CreateWizardProps) {
  const [step, setStep] = useState(0);

  // Step 0: Name + Searchable Profile
  const [name, setName] = useState("");
  const [profileQuery, setProfileQuery] = useState("");
  const [profiles, setProfiles] = useState<FingerprintProfile[]>([]);
  const [selectedProfile, setSelectedProfile] = useState("");
  const [showNewProfileForm, setShowNewProfileForm] = useState(false);
  const [newProfile, setNewProfile] = useState<FingerprintProfile>({
    name: "",
    brand: "",
    model: "",
    manufacturer: "",
    device: "",
    fingerprint: "",
    dpi: 420,
    resolution_w: 1080,
    resolution_h: 1920,
    imei: "",
    imei2: "",
    meid: "",
    phone_number: "",
    sim_operator: "",
    sim_operator_name: "",
    sim_country: "",
    sim_serial: "",
  });

  // Step 1: System Image + Performance Hardware
  const [native, setNative] = useState("");
  const [defaults, configure] = useState({
    default_abi: "",
    default_api_level: 34,
    default_tag: "",
  });
  const [images, setImages] = useState<SystemImage[]>([]);
  const [apiLevel, setApiLevel] = useState<number | null>(null);
  const [apiId, setApiId] = useState<string>("");
  const [abi, setAbi] = useState("");
  const [tag, setTag] = useState("");
  const [ramMb, setRamMb] = useState<number>(2048);
  const [cpuCores, setCpuCores] = useState<number>(2);
  const [diskGb, setDiskGb] = useState<number>(6);
  const [gpuMode, setGpuMode] = useState<string>("auto");
  const [hardwareKeyboard, setHardwareKeyboard] = useState(true);

  // UI / Progress State
  const [revision, retry] = useState(0);
  const [repairable, setRepairable] = useState(false);
  const [needsSetup, setNeedsSetup] = useState(false);
  const [loading, setLoading] = useState(false);
  const [creating, setCreating] = useState(false);
  const [createStage, setCreateStage] = useState<{
    stage: string;
    percent: number | null;
  }>({ stage: "", percent: null });
  const [installing, setInstalling] = useState(false);
  const [error, setError] = useState("");
  const [statusMsg, setStatusMsg] = useState("");

  const [downloadLines, setDownloadLines] = useState<string[]>([]);
  const [downloadPercent, setDownloadPercent] = useState<number | null>(null);
  const [downloadStats, setDownloadStats] = useState<{
    phase?: string;
    speedBps?: number;
    downloaded?: number;
    total?: number;
    threads?: number;
  }>({});
  const unlistenRef = useRef<UnlistenFn | null>(null);

  useEffect(() => {
    if (!isOpen) return;
    setError("");
    setStatusMsg("");
    setStep(0);
    setProfileQuery("");
    setShowNewProfileForm(false);
    setSelectedProfile("");
    setImages([]);
    setApiLevel(null);
    setApiId("");
    setAbi("");
    setTag("");
    setLoading(true);
    setDownloadLines([]);
    setDownloadPercent(null);
    setDownloadStats({});
    setCreateStage({ stage: "", percent: null });
    if (unlistenRef.current) {
      unlistenRef.current();
      unlistenRef.current = null;
    }

    const adjectives = [
      "Alpha",
      "Beta",
      "Delta",
      "Gamma",
      "Neo",
      "Optima",
      "Prime",
      "Swift",
      "Ultra",
    ];
    const nouns = [
      "Device",
      "Emu",
      "Lab",
      "Node",
      "Runner",
      "Sandbox",
      "Test",
      "VM",
    ];
    const rand = (arr: string[]) => arr[Math.floor(Math.random() * arr.length)];
    setName(`${rand(adjectives)}_${rand(nouns)}`);
  }, [isOpen]);

  useEffect(() => {
    if (!isOpen) return;
    let active = true;
    setError("");
    setRepairable(false);
    setNeedsSetup(false);
    setLoading(true);

    const sdkInfo = studio("info");
    Promise.all([
      sdkInfo
        .then((info) => {
          if (info.sdk && (!info.emulator || !info.adb)) return [];
          return invoke<SystemImage[]>("list_available_images_cmd", {
            forceRefresh: revision > 0 ? true : undefined,
          });
        })
        .catch((e) => {
          if (active) setError(e?.message ?? String(e));
          return [] as SystemImage[];
        }),
      invoke<FingerprintProfile[]>("list_profiles"),
      invoke<typeof defaults>("get_config"),
      sdkInfo,
    ])
      .then(([imgs, fpProfiles, cfg, info]) => {
        if (!active) return;
        setRepairable(!!info.repairTools);
        setNeedsSetup(!info.sdk || !info.adb || !info.emulator);
        setImages(imgs);
        setProfiles(
          [...fpProfiles].sort((a, b) => a.name.localeCompare(b.name)),
        );
        setNative(info.abi);
        if (info.recommendedCpu) setCpuCores(info.recommendedCpu);
        configure(cfg);
        if (imgs.length > 0) {
          const targetAbi =
            info.abi === "arm64-v8a" && cfg.default_abi === "x86_64"
              ? info.abi
              : cfg.default_abi;
          const preferred =
            imgs.find(
              (i) =>
                i.installed &&
                i.abi === targetAbi &&
                i.tag === cfg.default_tag &&
                i.api_level === cfg.default_api_level,
            ) ||
            imgs.find(
              (i) =>
                i.abi === targetAbi &&
                i.tag === cfg.default_tag &&
                i.api_level === cfg.default_api_level,
            ) ||
            imgs.find((i) => i.abi === targetAbi && i.tag === cfg.default_tag) ||
            imgs.find((i) => i.abi === info.abi) ||
            imgs[0];
          setApiLevel(preferred.api_level);
          setApiId(imageApiId(preferred));
          setAbi(preferred.abi);
          setTag(preferred.tag);
          setRamMb(
            preferred.api_level >= 36
              ? 2560
              : preferred.api_level >= 33
                ? 2048
                : 1536,
          );
        }
      })
      .catch((e: any) => {
        if (active) setError(e?.message ?? String(e));
      })
      .finally(() => {
        if (active) setLoading(false);
      });
    return () => {
      active = false;
    };
  }, [isOpen, revision]);

  const repairTools = async () => {
    setLoading(true);
    try {
      await studio("repair_tools");
      onRepaired();
      retry((n) => n + 1);
    } catch (e) {
      setError(String(e));
      setLoading(false);
    }
  };

  const filteredProfiles = useMemo(() => {
    const q = profileQuery.trim().toLowerCase();
    if (!q) return profiles;
    return profiles.filter((p) =>
      [p.name, p.brand, p.model, p.manufacturer]
        .join(" ")
        .toLowerCase()
        .includes(q),
    );
  }, [profiles, profileQuery]);

  const apiOptions = useMemo(() => {
    const seen = new Map<
      string,
      { id: string; level: number; installed: boolean }
    >();
    for (const img of images) {
      const id = imageApiId(img);
      const prev = seen.get(id);
      if (!prev) {
        seen.set(id, { id, level: img.api_level, installed: img.installed });
      } else if (img.installed && !prev.installed) {
        prev.installed = true;
      }
    }
    return [...seen.values()];
  }, [images]);

  const apiLevels = useMemo(() => {
    const levels = [...new Set(images.map((img) => img.api_level))];
    levels.sort((a, b) => b - a);
    return levels;
  }, [images]);

  const abis = useMemo(() => {
    if (!apiId) return [];
    const list = [
      ...new Set(
        images
          .filter((img) => imageApiId(img) === apiId)
          .map((img) => img.abi),
      ),
    ];
    list.sort((a, b) => {
      if (a === native) return -1;
      if (b === native) return 1;
      if (a === "x86_64") return -1;
      if (b === "x86_64") return 1;
      return a.localeCompare(b);
    });
    return list;
  }, [images, apiId, native]);

  const tags = useMemo(() => {
    if (!apiId || !abi) return [];
    const list = [
      ...new Set(
        images
          .filter((img) => imageApiId(img) === apiId && img.abi === abi)
          .map((img) => img.tag),
      ),
    ];
    list.sort((a, b) => {
      const rank = (t: string) =>
        t === "google_apis"
          ? 0
          : t === "google_apis_playstore"
            ? 1
            : t === "google_apis_ps16k"
              ? 2
              : t === "google_apis_playstore_ps16k"
                ? 3
                : 4;
      return rank(a) - rank(b) || a.localeCompare(b);
    });
    return list;
  }, [images, apiId, abi]);

  const currentDescription = useMemo(() => {
    if (!apiId || !abi || !tag) return "";
    const img = images.find(
      (i) => imageApiId(i) === apiId && i.abi === abi && i.tag === tag,
    );
    return img?.description ?? "";
  }, [images, apiId, abi, tag]);

  const handleApiChange = (nextApiId: string) => {
    setApiId(nextApiId);
    const matching = images
      .filter((img) => imageApiId(img) === nextApiId)
      .sort((a, b) => {
        const score = (i: SystemImage) =>
          Number(i.abi === native) * 4 +
          Number(i.tag === defaults.default_tag) * 2 +
          Number(Boolean(i.installed)) +
          Number(i.abi === defaults.default_abi);
        return score(b) - score(a);
      });
    if (matching.length > 0) {
      setApiLevel(matching[0].api_level);
      setRamMb(
        matching[0].api_level >= 36
          ? 2560
          : matching[0].api_level >= 33
            ? 2048
            : 1536,
      );
      setAbi(matching[0].abi);
      const tagMatches = matching.filter((img) => img.abi === matching[0].abi);
      setTag(tagMatches.length > 0 ? tagMatches[0].tag : "");
    } else {
      const parsed = parseInt(nextApiId, 10);
      setApiLevel(Number.isFinite(parsed) ? parsed : null);
      setAbi("");
      setTag("");
    }
  };

  const handleAbiChange = (newAbi: string) => {
    setAbi(newAbi);
    const matching = images.filter(
      (img) => imageApiId(img) === apiId && img.abi === newAbi,
    );
    setTag(matching.length > 0 ? matching[0].tag : "");
  };

  const handleNewProfileChange = (
    field: keyof FingerprintProfile,
    value: string | number,
  ) => {
    setNewProfile((prev) => ({ ...prev, [field]: value }));
  };

  const handleSaveNewProfile = async () => {
    if (
      !newProfile.name.trim() ||
      !newProfile.brand.trim() ||
      !newProfile.model.trim()
    ) {
      setError("Profile name, brand, and model are required");
      return;
    }
    setError("");
    try {
      const saved = await invoke<FingerprintProfile>("create_profile", {
        profile: newProfile,
      });
      setProfiles((prev) =>
        [...prev, saved].sort((a, b) => a.name.localeCompare(b.name)),
      );
      setSelectedProfile(saved.name);
      setShowNewProfileForm(false);
    } catch (e: any) {
      setError(e?.message ?? String(e));
    }
  };

  const handleDeleteProfile = async (profileName: string) => {
    try {
      if (!(await confirm("Delete " + profileName + "?"))) return;
      await invoke("delete_profile", { name: profileName });
      setProfiles((prev) => prev.filter((p) => p.name !== profileName));
      if (selectedProfile === profileName) setSelectedProfile("");
    } catch (e: any) {
      setError(e?.message ?? String(e));
    }
  };

  const selectedProfileObj = profiles.find((p) => p.name === selectedProfile);
  const release =
    selectedProfileObj?.fingerprint.split(":")[1]?.split("/")[0] || "";
  const required = (
    {
      "10": 29,
      "11": 30,
      "12": 31,
      "12L": 32,
      "13": 33,
      "14": 34,
      "15": 35,
      "16": 36,
      "17": 37,
      "18": 38,
    } as Record<string, number>
  )[release];

  useEffect(() => {
    if (required && images.length) {
      const match =
        images.find((i) => i.api_level === required && i.installed) ||
        images.find((i) => i.api_level === required);
      if (match) handleApiChange(imageApiId(match));
    }
  }, [required, images]);

  const installed = images.some(
    (i) =>
      imageApiId(i) === apiId && i.abi === abi && i.tag === tag && i.installed,
  );

  const handleCreate = async () => {
    if (!name.trim()) {
      setError("Device name is required");
      return;
    }
    if (apiLevel === null || !apiId || !abi || !tag) {
      setError("Please select a complete system image (API, ABI, and variant)");
      return;
    }
    setError("");
    setStatusMsg("");
    setDownloadLines([]);
    setDownloadPercent(null);

    if (required && required !== apiLevel) {
      setError("Profile requires API " + required);
      return;
    }
    if (
      abi !== native &&
      !(await confirm("Host ABI is " + native + ". Continue with " + abi + "?"))
    )
      return;
    const pkg = `system-images;android-${apiId};${tag};${abi}`;

    if (!installed) {
      if (
        !(await confirm(
          "Install this Android SDK package and accept the Android SDK license terms?" +
            "\n" +
            pkg,
        ))
      )
        return;
      setInstalling(true);
      try {
        if (
          "__TAURI_INTERNALS__" in window &&
          "transformCallback" in (window as any).__TAURI_INTERNALS__
        ) {
          const unlisten = await listen<{ package: string; line: string }>(
            "download-progress",
            (event) => {
              if (event.payload.package !== pkg) return;
              const pctMatch = event.payload.line.match(/(\d+)%/);
              if (pctMatch) setDownloadPercent(parseInt(pctMatch[1], 10));
              setDownloadLines((prev) => [
                ...prev.slice(-60),
                event.payload.line,
              ]);
            },
          );
          unlistenRef.current = unlisten;
        }
        setStatusMsg(`Downloading ${pkg}…`);
        await invoke("install_system_image_cmd", { package: pkg });
      } catch (e) {
        setError(String(e));
        return;
      } finally {
        unlistenRef.current?.();
        unlistenRef.current = null;
        setInstalling(false);
        setStatusMsg("");
      }
    }

    setCreating(true);
    setCreateStage({ stage: "Creating AVD & optimizing config…", percent: 25 });
    let unlistenOp: UnlistenFn | null = null;
    try {
      if (
        "__TAURI_INTERNALS__" in window &&
        "transformCallback" in (window as any).__TAURI_INTERNALS__
      ) {
        unlistenOp = await listen<OperationProgress>(
          "operation-progress",
          (ev) => {
            if (ev.payload.op === "create") {
              setCreateStage({
                stage: ev.payload.stage,
                percent: ev.payload.percent,
              });
            }
          },
        );
      }
      await invoke("create_device", {
        name: name.trim(),
        apiLevel,
        apiId,
        abi,
        tag,
        fingerprintProfile: selectedProfile || null,
        hardwareKeyboard,
        ramMb,
        cpuCores,
        diskGb,
        gpuMode,
      });
      notify(`Created "${name.trim()}" (${ramMb} MB RAM, GPU ${gpuMode})`, "success");
      setName("");
      setSelectedProfile("");
      onCreated();
      onClose();
    } catch (e: any) {
      setError(e?.message ?? String(e));
    } finally {
      unlistenOp?.();
      setCreating(false);
      setCreateStage({ stage: "", percent: null });
    }
  };

  if (!isOpen) return null;

  const busy = loading || creating || installing;

  return (
    <div
      className="modal-overlay"
      onClick={(e) => {
        if (!busy && e.target === e.currentTarget) onClose();
      }}
    >
      <div className="modal">
        <div className="modal-header">
          <h2>{"New Device"}</h2>
          <button
            className="btn-icon-only"
            disabled={busy}
            onClick={onClose}
            aria-label="Close"
          >
            <X />
          </button>
        </div>

        <div className="wizard-steps">
          {STEPS.map((label, i) => (
            <div
              key={label}
              className={`wizard-step ${i === step ? "active" : ""} ${i < step ? "done" : ""}`}
              onClick={() => {
                if (i < step && !busy) setStep(i);
              }}
            >
              <span className="wizard-step-num">
                {i < step ? <Check size={12} /> : `0${i + 1}`}
              </span>
              <span>{label}</span>
            </div>
          ))}
        </div>

        <div className="modal-body">
          {loading && (
            <div className="op-banner">
              <div className="op-banner-row">
                <span className="op-banner-stage">
                  <span className="spinner" />{" "}
                  {"Loading SDK images & profiles…"}
                </span>
              </div>
              <div className="progress-track">
                <div className="progress-fill indeterminate" />
              </div>
            </div>
          )}

          {step === 0 && (
            <>
              <div className="field-group">
                <label>{"Device Name"}</label>
                <input
                  type="text"
                  placeholder="My Device"
                  value={name}
                  onChange={(e) => setName(e.target.value)}
                  autoFocus
                  disabled={busy}
                />
              </div>

              <div className="field-group">
                <div
                  style={{
                    display: "flex",
                    alignItems: "center",
                    justifyContent: "space-between",
                  }}
                >
                  <label>
                    {`Device Profile (${profiles.length} available)`}
                  </label>
                  {selectedProfile && (
                    <button
                      className="btn-ghost btn-sm"
                      onClick={() => setSelectedProfile("")}
                    >
                      Clear selection
                    </button>
                  )}
                </div>

                {profiles.length > 0 && (
                  <div className="search-input-wrap">
                    <Search />
                    <input
                      type="text"
                      placeholder={"Filter profiles (e.g. Pixel 9, Galaxy S24, Xiaomi)…"}
                      value={profileQuery}
                      onChange={(e) => setProfileQuery(e.target.value)}
                      disabled={busy}
                    />
                  </div>
                )}

                {filteredProfiles.length > 0 ? (
                  <div className="profile-list">
                    {filteredProfiles.map((p) => (
                      <div
                        key={p.name}
                        className={`profile-card ${
                          selectedProfile === p.name ? "selected" : ""
                        }`}
                        onClick={() => {
                          setSelectedProfile(p.name);
                          setShowNewProfileForm(false);
                        }}
                      >
                        <div className="profile-card-main">
                          <div className="profile-card-name">{p.name}</div>
                          <div className="profile-card-meta">
                            {p.brand} · {p.model} · {p.resolution_w}×
                            {p.resolution_h} @ {p.dpi}dpi
                          </div>
                          {selectedProfile === p.name && p.fingerprint && (
                            <div className="profile-fp">{p.fingerprint}</div>
                          )}
                        </div>
                        <div className="profile-card-actions">
                          {selectedProfile === p.name && (
                            <span className="profile-check">
                              <Check size={14} />
                            </span>
                          )}
                          <button
                            className="btn-icon-only"
                            onClick={(e) => {
                              e.stopPropagation();
                              handleDeleteProfile(p.name);
                            }}
                            title="Delete profile"
                          >
                            <X size={13} />
                          </button>
                        </div>
                      </div>
                    ))}
                  </div>
                ) : (
                  <div className="image-desc">
                    {profiles.length
                      ? "No matching profiles."
                      : "No device profiles yet. You can continue with standard settings or create one below."}
                  </div>
                )}
              </div>

              {required && !apiLevels.includes(required) && (
                <div className="error-msg">API {required} unavailable</div>
              )}

              {!showNewProfileForm ? (
                <button
                  className="btn-secondary"
                  style={{ width: "100%" }}
                  onClick={() => setShowNewProfileForm(true)}
                  disabled={busy}
                >
                  <Plus /> Create Custom Profile
                </button>
              ) : (
                <div className="new-profile-form">
                  <div className="field-group">
                    <label>{"Profile Name"}</label>
                    <input
                      type="text"
                      placeholder="e.g. Galaxy S24"
                      value={newProfile.name}
                      onChange={(e) =>
                        handleNewProfileChange("name", e.target.value)
                      }
                    />
                  </div>
                  <div className="profile-form-row">
                    <div className="field-group">
                      <label>{"Brand"}</label>
                      <input
                        type="text"
                        placeholder="samsung"
                        value={newProfile.brand}
                        onChange={(e) =>
                          handleNewProfileChange("brand", e.target.value)
                        }
                      />
                    </div>
                    <div className="field-group">
                      <label>Model</label>
                      <input
                        type="text"
                        placeholder="SM-S928B"
                        value={newProfile.model}
                        onChange={(e) =>
                          handleNewProfileChange("model", e.target.value)
                        }
                      />
                    </div>
                  </div>
                  <div className="profile-form-row">
                    <div className="field-group">
                      <label>{"Manufacturer"}</label>
                      <input
                        type="text"
                        placeholder="samsung"
                        value={newProfile.manufacturer}
                        onChange={(e) =>
                          handleNewProfileChange("manufacturer", e.target.value)
                        }
                      />
                    </div>
                    <div className="field-group">
                      <label>{"Device Code"}</label>
                      <input
                        type="text"
                        placeholder="e3q"
                        value={newProfile.device}
                        onChange={(e) =>
                          handleNewProfileChange("device", e.target.value)
                        }
                      />
                    </div>
                  </div>
                  <div className="field-group">
                    <label>Fingerprint</label>
                    <input
                      type="text"
                      placeholder="samsung/e3qxxx/e3q:14/UP1A..."
                      value={newProfile.fingerprint}
                      onChange={(e) =>
                        handleNewProfileChange("fingerprint", e.target.value)
                      }
                    />
                  </div>
                  <div className="profile-form-row">
                    <div className="field-group">
                      <label>DPI</label>
                      <input
                        type="number"
                        value={newProfile.dpi}
                        onChange={(e) =>
                          handleNewProfileChange(
                            "dpi",
                            parseInt(e.target.value, 10) || 0,
                          )
                        }
                      />
                    </div>
                    <div className="field-group">
                      <label>{"Resolution (W×H)"}</label>
                      <div style={{ display: "flex", gap: 6, alignItems: "center" }}>
                        <input
                          type="number"
                          value={newProfile.resolution_w}
                          onChange={(e) =>
                            handleNewProfileChange(
                              "resolution_w",
                              parseInt(e.target.value, 10) || 0,
                            )
                          }
                          style={{ flex: 1 }}
                        />
                        <span>×</span>
                        <input
                          type="number"
                          value={newProfile.resolution_h}
                          onChange={(e) =>
                            handleNewProfileChange(
                              "resolution_h",
                              parseInt(e.target.value, 10) || 0,
                            )
                          }
                          style={{ flex: 1 }}
                        />
                      </div>
                    </div>
                  </div>
                  <div style={{ display: "flex", gap: 8, marginTop: 4 }}>
                    <button
                      className="btn-primary btn-sm"
                      onClick={handleSaveNewProfile}
                      disabled={busy}
                    >
                      {"Save Profile"}
                    </button>
                    <button
                      className="btn-secondary btn-sm"
                      onClick={() => setShowNewProfileForm(false)}
                    >
                      {"Cancel"}
                    </button>
                  </div>
                </div>
              )}
            </>
          )}

          {step === 1 && (
            <>
              <div className="field-group">
                <div
                  style={{
                    display: "flex",
                    alignItems: "center",
                    justifyContent: "space-between",
                  }}
                >
                  <label>{"API Level"}</label>
                  <button
                    className="btn-ghost btn-sm"
                    disabled={busy}
                    onClick={() => retry((n) => n + 1)}
                    title="Refresh SDK catalog"
                  >
                    <RefreshCw size={12} /> Refresh
                  </button>
                </div>
                <select
                  value={apiId}
                  onChange={(e) => handleApiChange(e.target.value)}
                  disabled={busy || !!required || apiOptions.length === 0}
                >
                  {apiOptions.length === 0 && (
                    <option value="">-- None available --</option>
                  )}
                  {apiOptions.map((opt) => (
                    <option key={opt.id} value={opt.id}>
                      API {opt.id} · {androidVersion(opt.level, opt.id)}
                      {opt.installed ? " (Installed)" : ""}
                    </option>
                  ))}
                </select>
              </div>

              <div className="profile-form-row">
                <div className="field-group">
                  <label>{"ABI (Architecture)"}</label>
                  <select
                    value={abi}
                    onChange={(e) => handleAbiChange(e.target.value)}
                    disabled={busy || abis.length === 0}
                  >
                    {abis.length === 0 && (
                      <option value="">-- Select API first --</option>
                    )}
                    {abis.map((a) => (
                      <option key={a} value={a}>
                        {a}
                      </option>
                    ))}
                  </select>
                </div>

                <div className="field-group">
                  <label>{"Variant (Tag)"}</label>
                  <select
                    value={tag}
                    onChange={(e) => setTag(e.target.value)}
                    disabled={busy || tags.length === 0}
                  >
                    {tags.length === 0 && (
                      <option value="">-- Select ABI first --</option>
                    )}
                    {tags.map((tItem) => (
                      <option key={tItem} value={tItem}>
                        {tagDisplayName(tItem)}
                      </option>
                    ))}
                  </select>
                </div>
              </div>

              <div className="image-status-row">
                <span
                  className={`image-status-indicator ${installed ? "installed" : "remote"}`}
                >
                  <span
                    className={`status-dot ${installed ? "running" : "busy"}`}
                  />
                  {installed
                    ? "Installed locally"
                    : "8-thread fast download on create"}
                </span>
                {currentDescription && (
                  <span className="image-desc">{currentDescription}</span>
                )}
              </div>

              <div className="wizard-divider">
                <div className="wizard-section-label">
                  Hardware & Performance
                </div>
                <div className="hw-wizard-grid">
                  <div className="field-group">
                    <label>RAM</label>
                    <select
                      value={ramMb}
                      disabled={busy}
                      onChange={(e) => setRamMb(Number(e.target.value))}
                    >
                      {[1536, 2048, 2560, 3072, 4096, 6144].map((n) => (
                        <option key={n} value={n}>
                          {n} MB ({(n / 1024).toFixed(n % 1024 ? 1 : 0)} GB)
                        </option>
                      ))}
                    </select>
                  </div>
                  <div className="field-group">
                    <label>CPU Cores</label>
                    <select
                      value={cpuCores}
                      disabled={busy}
                      onChange={(e) => setCpuCores(Number(e.target.value))}
                    >
                      {[2, 4, 6, 8].map((n) => (
                        <option key={n} value={n}>
                          {n} cores
                        </option>
                      ))}
                    </select>
                  </div>
                  <div className="field-group">
                    <label>GPU Acceleration</label>
                    <select
                      value={gpuMode}
                      disabled={busy}
                      onChange={(e) => setGpuMode(e.target.value)}
                    >
                      <option value="auto">Auto (Recommended)</option>
                      <option value="host">Host GPU (Hardware)</option>
                      <option value="swiftshader_indirect">SwiftShader</option>
                      <option value="off">Disabled (Software)</option>
                    </select>
                  </div>
                  <div className="field-group">
                    <label>Storage</label>
                    <select
                      value={diskGb}
                      disabled={busy}
                      onChange={(e) => setDiskGb(Number(e.target.value))}
                    >
                      {[4, 6, 8, 12, 16].map((n) => (
                        <option key={n} value={n}>
                          {n} GB
                        </option>
                      ))}
                    </select>
                  </div>
                </div>
              </div>

              <label className="checkbox-label">
                <input
                  type="checkbox"
                  checked={hardwareKeyboard}
                  onChange={(e) => setHardwareKeyboard(e.target.checked)}
                  disabled={busy}
                />
                <span>
                  {"Enable hardware keyboard (use PC keyboard in emulator)"}
                </span>
              </label>
            </>
          )}

          {installing && (
            <div className="download-progress">
              <div className="op-banner-row">
                <span className="op-banner-stage">
                  <span className="spinner" /> {statusMsg || "Downloading…"}
                </span>
                <span className="op-banner-meta">
                  {downloadStats.speedBps && downloadStats.speedBps > 0
                    ? `${(downloadStats.speedBps / (1024 * 1024)).toFixed(1)} MB/s · ${downloadStats.threads || 8}x · `
                    : ""}
                  {downloadPercent !== null ? `${downloadPercent}%` : "…"}
                </span>
              </div>
              <div className="progress-track lg">
                <div
                  className={`progress-fill ${
                    downloadPercent === null ? "indeterminate" : ""
                  }`}
                  style={
                    downloadPercent !== null
                      ? { width: `${downloadPercent}%` }
                      : undefined
                  }
                />
              </div>
              {downloadLines.length > 0 && (
                <div className="download-lines">
                  {downloadLines.slice(-6).map((line, i) => (
                    <div key={i}>{line}</div>
                  ))}
                </div>
              )}
            </div>
          )}

          {creating && (
            <div className="op-banner">
              <div className="op-banner-row">
                <span className="op-banner-stage">
                  <span className="spinner" />{" "}
                  {createStage.stage || "Creating device…"}
                </span>
                {createStage.percent !== null && (
                  <span className="op-banner-meta">{createStage.percent}%</span>
                )}
              </div>
              <div className="progress-track lg">
                <div
                  className={`progress-fill ${
                    createStage.percent === null ? "indeterminate" : ""
                  }`}
                  style={
                    createStage.percent !== null
                      ? { width: `${createStage.percent}%` }
                      : undefined
                  }
                />
              </div>
            </div>
          )}

          {error && <p className="error-msg">{error}</p>}

          {repairable ? (
            <button
              className="btn-primary"
              disabled={busy}
              onClick={repairTools}
            >
              {"Repair SDK layout"}
            </button>
          ) : (
            needsSetup && (
              <button
                className="btn-secondary"
                disabled={busy}
                onClick={onSetup}
              >
                {"Finish Android SDK setup in Workspace"}
              </button>
            )
          )}
        </div>

        <div className="modal-actions">
          <button
            className="btn-secondary"
            onClick={() => (installing ? studio("cancel") : onClose())}
            disabled={creating}
          >
            {"Cancel"}
          </button>
          <div style={{ display: "flex", gap: 8 }}>
            {step > 0 && (
              <button
                className="btn-secondary"
                onClick={() => setStep((s) => Math.max(s - 1, 0))}
                disabled={busy}
              >
                {"Back"}
              </button>
            )}
            {step < STEPS.length - 1 ? (
              <button
                className="btn-primary"
                onClick={() => setStep((s) => Math.min(s + 1, STEPS.length - 1))}
                disabled={busy || repairable || !images.length}
              >
                {"Next"}
              </button>
            ) : (
              <button
                className="btn-primary"
                onClick={handleCreate}
                disabled={busy || !abi || !tag || apiLevel === null}
              >
                {installing
                  ? "Downloading…"
                  : creating
                    ? "Creating…"
                    : "Create Device"}
              </button>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
