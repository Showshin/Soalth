import http from "node:http";
import { expect, test } from "@playwright/test";
test.beforeEach(async ({ page }) => {
  await page.addInitScript(() => {
    const devices = ["Atlas", "Delta"].map((display_name, i) => ({
      id: display_name.toLowerCase(),
      display_name,
      status: i ? "booting" : "stopped",
      port: i ? 5554 : 0,
      api_level: 31,
      profile: "Pixel 6",
    }));
    const calls: any[] = [];
    Object.assign(window, {
      calls,
      __TAURI_INTERNALS__: {
        invoke: async (cmd: string, args: any = {}) => {
          calls.push({ cmd, args });
          if (cmd === "list_devices") return devices;
          if (cmd === "get_config")
            return {
              default_abi: "x86_64",
              default_tag: "google_apis",
              default_api_level: 34,
            };
          if (cmd === "list_profiles")
            return [{ name: "Android 12", fingerprint: "a/b/c:12/d/e:f/g" }];
          if (cmd === "list_available_images_cmd")
            return [34, 31].flatMap((api_level) =>
              ["x86_64", "arm64-v8a"].map((abi) => ({
                api_level,
                abi,
                tag: "google_apis",
              })),
            );
          if (cmd === "studio")
            return {
              info: {
                abi: "arm64-v8a",
                sdk: true,
                adb: true,
                emulator: true,
                free: 1024,
              },
              preferences: {},
              storage: [],
              images: [],
              history: [],
            }[args.op];
          if (cmd === "plugin:dialog|message") return "Cancel";
          return null;
        },
      },
    });
  });
  await page.goto("/");
  await expect(page.locator(".device-card")).toHaveCount(2);
});
test("filter and select", async ({ page }) => {
  await page.locator("#search").fill("atl");
  await expect(page.locator(".device-card")).toHaveCount(1);
  await page.locator(".device-card").click();
  await expect(page.locator(".panel-device-name")).toContainText("Atlas");
  await page.screenshot({ path: ".test-results/desktop.png" });
});
test("no boot kill", async ({ page }) => {
  await page.waitForTimeout(5300);
  expect(
    await page.evaluate(() =>
      window.calls.some((x) => x.cmd === "stop_device" || x.args.op === "stop"),
    ),
  ).toBe(false);
});
test("cancel delete", async ({ page }) => {
  await page.locator(".btn-danger").first().click();
  expect(
    await page.evaluate(() =>
      window.calls.some((x) => x.cmd === "plugin:dialog|message"),
    ),
  ).toBe(true);
  expect(
    await page.evaluate(() => window.calls.some((x) => x.args.op === "delete")),
  ).toBe(false);
});
test("profile pins Android release and ARM host", async ({ page }) => {
  await page.getByText("New device", { exact: true }).first().click();
  await page.locator(".profile-card").first().click();
  await page.locator(".modal-actions .btn-primary").click();
  await expect(page.locator(".modal select").first()).toHaveValue("31");
  await expect(page.locator(".modal select").nth(1)).toHaveValue("arm64-v8a");
});
test("workspace and grid", async ({ page }) => {
  await page.getByText("Workspace", { exact: true }).click();
  await expect(page.getByText("Storage & recovery")).toBeVisible();
  await page.getByText("Grid", { exact: true }).click();
  await expect(page.locator("article")).toHaveCount(2);
});
test("settings shortcut and theme toggle", async ({ page }) => {
  await page.keyboard.press("Control+,");
  await expect(page.locator(".settings-panel")).toBeVisible();
  await page.locator(".settings-close-btn").click();
  await page.getByTitle("Theme").click();
  await expect(page.locator(".app")).toHaveAttribute("data-theme", "light");
  await page.getByTitle("Theme").click();
  await expect(page.locator(".app")).toHaveAttribute("data-theme", "dark");
});
test("management and offline tool states", async ({ page }) => {
  await page.getByText("Manage", { exact: true }).click();
  await expect(page.getByText("Snapshots", { exact: true })).toBeVisible();
  await expect(
    page.locator(".desk button").filter({ hasText: /^save$/ }),
  ).toBeDisabled();
  await page.getByText("Developer", { exact: true }).click();
  await expect(page.getByText("Start the device to continue.")).toBeVisible();
});
test("SDK setup errors leave bundled profiles visible (#10)", async ({
  page,
}) => {
  await page.evaluate(() => {
    const bridge = (window as any).__TAURI_INTERNALS__;
    const invoke = bridge.invoke;
    bridge.invoke = (cmd: string, args: unknown) =>
      cmd === "list_available_images_cmd"
        ? Promise.reject("Open Workspace to install command-line tools")
        : invoke(cmd, args);
  });
  await page.getByText("New device", { exact: true }).first().click();
  await expect(page.locator(".error-msg")).toContainText("Open Workspace");
  await expect(page.locator(".profile-card")).toContainText("Android 12");
});

test("repair unpacked SDK tools and retry without losing device name (#10)", async ({
  page,
}) => {
  await page.evaluate(() => {
    const bridge = (window as any).__TAURI_INTERNALS__;
    const invoke = bridge.invoke;
    let repaired = false;
    bridge.invoke = async (cmd: string, args: any) => {
      if (cmd === "studio" && args.op === "repair_tools") {
        repaired = true;
        return "SDK tools ready";
      }
      if (!repaired && cmd === "studio" && args.op === "info")
        return { sdk: false, repairTools: true, abi: "arm64-v8a" };
      if (!repaired && cmd === "list_available_images_cmd")
        throw new Error("Unpacked SDK tools found");
      return invoke(cmd, args);
    };
  });
  await page.getByText("New device", { exact: true }).first().click();
  await page.getByPlaceholder("My Device").fill("Ultra_Lab");
  await expect(page.getByRole("button", { name: "Next" })).toBeDisabled();
  await page.getByRole("button", { name: "Repair SDK layout" }).click();
  await expect(page.getByRole("button", { name: "Next" })).toBeEnabled();
  await expect(page.getByPlaceholder("My Device")).toHaveValue("Ultra_Lab");
  await expect(page.locator(".error-msg")).toHaveCount(0);
  await page.getByRole("button", { name: "Next" }).click();
  await expect(page.locator(".modal select").first()).toHaveValue("34");
});

test("incomplete SDK links to package installation without fetching images", async ({
  page,
}) => {
  await page.evaluate(() => {
    const bridge = (window as any).__TAURI_INTERNALS__;
    const invoke = bridge.invoke;
    bridge.invoke = async (cmd: string, args: any) =>
      cmd === "studio" && args.op === "info"
        ? { sdk: true, emulator: false, adb: false, abi: "arm64-v8a" }
        : invoke(cmd, args);
  });
  await page.getByText("New device", { exact: true }).first().click();
  await page.getByText("Finish Android SDK setup in Workspace").click();
  await expect(
    page.getByText("Install emulator", { exact: true }),
  ).toBeEnabled();
  expect(
    await page.evaluate(() =>
      (window as any).calls.some(
        (c: any) => c.cmd === "list_available_images_cmd",
      ),
    ),
  ).toBe(false);
});

test("create device flow with profile search and smart hardware defaults", async ({
  page,
}) => {
  await page.evaluate(() => {
    const bridge = (window as any).__TAURI_INTERNALS__;
    const invoke = bridge.invoke;
    bridge.invoke = async (cmd: string, args: any) => {
      if (cmd === "list_profiles")
        return [
          {
            name: "Samsung Galaxy S24 Ultra",
            brand: "samsung",
            model: "SM-S928B",
            manufacturer: "samsung",
            device: "e3q",
            fingerprint: "samsung/e3qxxx/e3q:14/UP1A/1:user/release-keys",
            dpi: 560,
            resolution_w: 1440,
            resolution_h: 3120,
          },
          {
            name: "Pixel 8",
            brand: "google",
            model: "Pixel 8",
            manufacturer: "Google",
            device: "shiba",
            fingerprint: "google/shiba/shiba:14/UQ1A/1:user/release-keys",
            dpi: 428,
            resolution_w: 1080,
            resolution_h: 2400,
          },
        ];
      if (cmd === "list_available_images_cmd")
        return [
          {
            api_level: 34,
            abi: "arm64-v8a",
            tag: "google_apis",
            description: "Android 14",
            installed: true,
          },
        ];
      return invoke(cmd, args);
    };
  });
  await page.getByText("New device", { exact: true }).first().click();
  await expect(page.locator(".profile-card")).toHaveCount(2);
  await page.getByPlaceholder(/Filter profiles/i).fill("S24");
  await expect(page.locator(".profile-card")).toHaveCount(1);
  await page.locator(".profile-card").first().click();
  await page.getByPlaceholder("My Device").fill("Galaxy_S24_Lab");
  await page.screenshot({ path: ".test-results/wizard-step1.png" });
  await page.getByRole("button", { name: "Next" }).click();
  await expect(page.getByText("Installed locally")).toBeVisible();
  await page.screenshot({ path: ".test-results/wizard-step2.png" });
  await page.getByRole("button", { name: "Create Device" }).click();
  const createCall = await page.evaluate(() =>
    (window as any).calls.find((c: any) => c.cmd === "create_device"),
  );
  expect(createCall).toBeTruthy();
  expect(createCall.args.name).toBe("Galaxy_S24_Lab");
  expect(createCall.args.ramMb).toBe(2048);
  expect(createCall.args.gpuMode).toBe("auto");
});

test("start, cold boot, force stop unresponsive, and optimize low-RAM/GPU-off config", async ({
  page,
}) => {
  await page.evaluate(() => {
    const bridge = (window as any).__TAURI_INTERNALS__;
    const invoke = bridge.invoke;
    bridge.invoke = async (cmd: string, args: any) => {
      if (cmd === "list_devices")
        return [
          {
            id: "galaxy_s24_lab",
            display_name: "Galaxy_S24_Lab",
            status: "stopped",
            port: 0,
            api_level: 34,
            profile: "pixel_6_pro",
            fingerprint_profile: "Samsung Galaxy S24 Ultra",
          },
          {
            id: "canary_node",
            display_name: "Canary_Node",
            status: "unresponsive",
            port: 5556,
            api_level: 34,
            profile: "pixel_6_pro",
            fingerprint_profile: null,
          },
        ];
      if (cmd === "studio" && args.op === "resources" && args.id === "galaxy_s24_lab")
        return {
          "hw.ramSize": "1536M",
          "hw.gpu.enabled": "no",
          "hw.gpu.mode": "off",
        };
      return invoke(cmd, args);
    };
  });
  // Trigger refresh by selecting/waiting
  await page.waitForTimeout(3200);
  await page.locator(".device-card").filter({ hasText: "Galaxy_S24_Lab" }).click();
  await expect(page.getByRole("button", { name: "Optimize Config" })).toBeVisible();
  await page.screenshot({ path: ".test-results/desktop-dark.png" });
  await page.getByRole("button", { name: "Optimize Config" }).click();
  const optCall = await page.evaluate(() =>
    (window as any).calls.find(
      (c: any) => c.cmd === "operation" && c.args.op === "optimize",
    ),
  );
  expect(optCall).toBeTruthy();

  // Cold boot button invokes operation("start", id, { cold_boot: true })
  await page.getByRole("button", { name: "Cold Boot" }).click();
  const coldCall = await page.evaluate(() =>
    (window as any).calls.find(
      (c: any) =>
        c.cmd === "operation" &&
        c.args.op === "start" &&
        c.args.v?.cold_boot === true,
    ),
  );
  expect(coldCall).toBeTruthy();

  // Select unresponsive device -> Force Stop button must be visible and call stop with force: true
  await page.locator(".device-card").filter({ hasText: "Canary_Node" }).click();
  await expect(page.getByRole("button", { name: "Force Stop" })).toBeVisible();
  await page.getByRole("button", { name: "Force Stop" }).click();
  const forceCall = await page.evaluate(() =>
    (window as any).calls.find(
      (c: any) =>
        c.cmd === "operation" &&
        c.args.op === "stop" &&
        c.args.v?.force === true,
    ),
  );
  expect(forceCall).toBeTruthy();

  // Capture light theme screenshot too
  await page.getByTitle("Theme").click();
  await page.waitForTimeout(200);
  await page.screenshot({ path: ".test-results/desktop-light.png" });
});

test("custom Android Display Studio: side hardware rail, FPS pills, pause/zoom, text & deep link", async ({
  page,
}) => {
  // 1x1 valid PNG in base64
  const tinyPng =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";
  await page.evaluate((png) => {
    const bridge = (window as any).__TAURI_INTERNALS__;
    const orig = bridge.invoke;
    bridge.invoke = async (cmd: string, args: any) => {
      if (cmd === "list_devices")
        return [
          {
            id: "pixel_live",
            display_name: "Pixel_Live",
            status: "running",
            port: 5554,
            api_level: 34,
            profile: "pixel_9_pro",
            fingerprint_profile: "Google Pixel 9 Pro",
          },
        ];
      if (cmd === "studio" && args.op === "frame") return png;
      if (cmd === "studio" && args.op === "stats") return { cpu: 12, ram: 1800, total: 4096 };
      if (cmd === "take_screenshot") {
        (window as any).calls.push({ cmd, args });
        return "pixel_live_shot.png";
      }
      return orig(cmd, args);
    };
  }, tinyPng);

  await page.waitForTimeout(3200);
  await page.locator(".device-card").filter({ hasText: "Pixel_Live" }).click();
  await page.getByRole("button", { name: "Display", exact: true }).click();

  await expect(page.locator(".disp-chassis img")).toBeVisible();
  await expect(page.locator(".disp-live-pill")).toContainText("LIVE");
  await expect(page.locator(".disp-fps-btn")).toHaveCount(0);

  // Pause & Resume stream
  await page.getByRole("button", { name: "Pause" }).click();
  await expect(page.locator(".disp-live-pill")).toContainText("PAUSED");
  await page.getByRole("button", { name: "Resume" }).click();

  // Zoom Fit <-> 1:1
  await page.getByRole("button", { name: "1:1" }).click();
  await expect(page.locator(".disp-viewport")).toHaveClass(/zoom-full/);
  await page.getByRole("button", { name: "Fit" }).click();

  // Hardware vertical side rail actions
  await page.getByTitle("Power / Wake").click();
  await page.getByTitle("Volume up").click();
  await page.getByTitle("Back").click();
  await page.getByTitle("Home").click();
  await page.getByTitle("Overview").click();
  await page.getByTitle("Capture screenshot").click();
  await page.getByTitle("Rotate 90°").click();

  // Open Quick Input strip -> send text & open deep link
  await page.getByTitle("Type text or open Deep Link").click();
  await page.locator(".disp-cmd-input").fill("hello soalth");
  await page.getByRole("button", { name: "Send text" }).click();

  await page.getByRole("button", { name: "Deep Link / URL" }).click();
  await page.locator(".disp-cmd-input").fill("myapp://checkout/42");
  await page.getByRole("button", { name: "Open URL" }).click();

  const recorded = await page.evaluate(() => (window as any).calls);
  expect(
    recorded.some(
      (c: any) => c.cmd === "studio" && c.args.op === "input" && c.args.v === "keyevent KEYCODE_POWER",
    ),
  ).toBe(true);
  expect(
    recorded.some(
      (c: any) => c.cmd === "studio" && c.args.op === "input" && c.args.v === "keyevent 24",
    ),
  ).toBe(true);
  expect(
    recorded.some(
      (c: any) => c.cmd === "studio" && c.args.op === "input" && c.args.v === "keyevent 4",
    ),
  ).toBe(true);
  expect(recorded.some((c: any) => c.cmd === "take_screenshot")).toBe(true);
  expect(
    recorded.some(
      (c: any) => c.cmd === "studio" && c.args.op === "input_text" && c.args.v === "hello soalth",
    ),
  ).toBe(true);
  expect(
    recorded.some(
      (c: any) => c.cmd === "studio" && c.args.op === "open_url" && c.args.v === "myapp://checkout/42",
    ),
  ).toBe(true);
});

test("Workspace MCP & API Server: endpoint, tool count, and 7 popular AI client configs", async ({
  page,
}) => {
  await page.getByText("Workspace", { exact: true }).click();
  await expect(page.getByText("MCP & API Server")).toBeVisible();
  await expect(page.getByText("29 tools · 4 resources")).toBeVisible();

  const codeBox = page.locator(".ws-mcp-code");
  const targetBox = page.locator(".ws-mcp-target");

  // Default: Claude Code
  await expect(codeBox).toContainText("claude mcp add --transport http soalth");
  await expect(targetBox).toHaveText("Terminal CLI");

  // Codex (TOML)
  await page.getByRole("tab", { name: "Codex" }).click();
  await expect(codeBox).toContainText("[mcp_servers.soalth]");
  await expect(codeBox).toContainText("http_headers");
  await expect(targetBox).toHaveText("~/.codex/config.toml");

  // OpenCode (opencode.json)
  await page.getByRole("tab", { name: "OpenCode" }).click();
  await expect(codeBox).toContainText("opencode.ai/config.json");
  await expect(codeBox).toContainText("\"type\": \"remote\"");
  await expect(targetBox).toHaveText("opencode.json");

  // Cursor
  await page.getByRole("tab", { name: "Cursor" }).click();
  await expect(codeBox).toContainText("\"mcpServers\"");
  await expect(targetBox).toHaveText(".cursor/mcp.json");

  // VS Code
  await page.getByRole("tab", { name: "VS Code" }).click();
  await expect(codeBox).toContainText("\"servers\"");
  await expect(codeBox).toContainText("\"type\": \"http\"");
  await expect(targetBox).toHaveText(".vscode/mcp.json");

  // Antigravity
  await page.getByRole("tab", { name: "Antigravity" }).click();
  await expect(codeBox).toContainText("\"serverUrl\"");
  await expect(targetBox).toHaveText("mcp_config.json");

  // Claude Desktop (Stdio)
  await page.getByRole("tab", { name: "Claude Desktop" }).click();
  await expect(codeBox).toContainText("--mcp-stdio");
  await expect(targetBox).toHaveText("claude_desktop_config.json");
});

test("standalone detached Android Display Window (?window=display) renders custom chrome & hardware rail", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const w = window as any;
    w.dwCalls = [];
    // Generate a realistic 9:20 phone-ratio PNG (360x800) to exercise vertical fit & scrollbar absence
    let cachedPng = "";
    const getPhonePng = () => {
      if (cachedPng) return cachedPng;
      const c = document.createElement("canvas");
      c.width = 360;
      c.height = 800;
      const ctx = c.getContext("2d")!;
      ctx.fillStyle = "#141820";
      ctx.fillRect(0, 0, 360, 800);
      ctx.fillStyle = "#e85d3a";
      ctx.fillRect(28, 60, 304, 120);
      ctx.fillStyle = "#ffffff";
      ctx.font = "bold 24px sans-serif";
      ctx.fillText("Pixel 9 Pro", 46, 130);
      cachedPng = c.toDataURL("image/png").split(",")[1];
      return cachedPng;
    };
    w.__TAURI_INTERNALS__ = {
      invoke: async (cmd: string, args: any) => {
        w.dwCalls.push({ cmd, args });
        if (cmd === "list_devices")
          return [
            {
              id: "pixel_detached",
              display_name: "Pixel_9_Pro",
              status: "running",
              port: 5556,
              api_level: 34,
              profile: "pixel_9_pro",
              fingerprint_profile: "Google Pixel 9 Pro",
            },
          ];
        if (cmd === "studio" && args.op === "frame") return getPhonePng();
        if (cmd === "studio" && args.op === "input") return "OK";
        if (cmd === "studio" && args.op === "input_text") return "OK";
        return null;
      },
    };
  });

  await page.setViewportSize({ width: 396, height: 756 });
  await page.goto("/?window=display&id=pixel_detached&name=Pixel_9_Pro&port=5556");
  // Must render standalone floating window, NOT main Soalth sidebar
  await expect(page.locator(".dw-root")).toBeVisible();
  await expect(page.locator(".app-sidebar")).toHaveCount(0);
  await expect(page.locator(".dw-device-name")).toHaveText("Pixel_9_Pro");
  await expect(page.locator(".disp-shell.detached")).toBeVisible();
  await expect(page.locator(".disp-shell.detached .disp-bar")).toHaveCount(0);
  await expect(page.locator(".disp-chassis img")).toBeVisible();

  // Verify zero vertical or horizontal scrollbar at both default (396x756) and tall (460x936) window sizes
  for (const vp of [
    { width: 396, height: 756 },
    { width: 460, height: 936 },
  ]) {
    await page.setViewportSize(vp);
    const scrollMetrics = await page.locator(".disp-viewport").evaluate((el) => {
      const style = getComputedStyle(el);
      return {
        overflowY: style.overflowY,
        overflowX: style.overflowX,
        scrollHeight: el.scrollHeight,
        clientHeight: el.clientHeight,
        scrollWidth: el.scrollWidth,
        clientWidth: el.clientWidth,
      };
    });
    expect(scrollMetrics.overflowY).toBe("hidden");
    expect(scrollMetrics.scrollHeight).toBeLessThanOrEqual(scrollMetrics.clientHeight);
    expect(scrollMetrics.scrollWidth).toBeLessThanOrEqual(scrollMetrics.clientWidth);
  }
  await page.setViewportSize({ width: 396, height: 756 });
  await page.screenshot({ path: ".test-results/display-detached-live.png" });

  // Fixed 60 FPS only (no FPS cycler button), Pin toggle, and icon-only hardware rail work cleanly
  await expect(page.locator(".dw-fps-pill")).toHaveCount(0);

  await page.getByTitle("Pin always on top").click();
  await expect(page.getByTitle("Unpin always on top")).toBeVisible();
  await page.getByTitle("Power / Wake").click();
  await page.getByTitle("Back").click();

  // Direct keyboard typing in detached window forwards uppercase and real Shift+digit symbols
  await page.keyboard.press("Shift+A");
  await page.keyboard.down("Shift");
  await page.keyboard.press("Digit2");
  await page.keyboard.up("Shift");
  await page.keyboard.down("Shift");
  await page.keyboard.press("Digit1");
  await page.keyboard.up("Shift");
  await page.keyboard.press("Space");

  const calls = await page.evaluate(() => (window as any).dwCalls);
  expect(
    calls.some(
      (c: any) =>
        c.cmd === "studio" &&
        c.args.op === "input" &&
        c.args.v === "keyevent KEYCODE_POWER",
    ),
  ).toBe(true);
  expect(
    calls.some(
      (c: any) =>
        c.cmd === "studio" && c.args.op === "input_text" && c.args.v === "A",
    ),
  ).toBe(true);
  expect(
    calls.some(
      (c: any) =>
        c.cmd === "studio" && c.args.op === "input_text" && c.args.v === "@",
    ),
  ).toBe(true);
  expect(
    calls.some(
      (c: any) =>
        c.cmd === "studio" && c.args.op === "input_text" && c.args.v === "!",
    ),
  ).toBe(true);
  expect(
    calls.some(
      (c: any) =>
        c.cmd === "studio" &&
        c.args.op === "input" &&
        c.args.v === "keyevent KEYCODE_SPACE",
    ),
  ).toBe(true);
});

test("detached Display Window recovers offline device via Restart & shows emulator log", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const w = window as any;
    w.dwCalls = [];
    w.__TAURI_INTERNALS__ = {
      invoke: async (cmd: string, args: any) => {
        w.dwCalls.push({ cmd, args });
        if (cmd === "list_devices")
          return [
            {
              id: "testchess",
              display_name: "TestChess",
              status: "offline",
              port: 5554,
              api_level: 35,
              profile: "Pixel 8",
              fingerprint_profile: "Pixel 8",
            },
          ];
        if (cmd === "studio" && args.op === "emu_log")
          return {
            summary: "ERROR | GPU driver failed to initialize headless context.",
            tail: "ERROR | GPU driver failed to initialize headless context.",
          };
        return null;
      },
    };
  });

  await page.setViewportSize({ width: 396, height: 756 });
  await page.goto("/?window=display&id=testchess&name=TestChess&port=5554");
  await expect(page.getByText("Device is offline")).toBeVisible();
  await expect(page.locator(".dw-boot-error")).toContainText("GPU driver failed");
  await expect(page.getByRole("button", { name: "Restart device" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Force Stop" })).toBeVisible();
  await page.screenshot({ path: ".test-results/display-offline-recovery.png" });

  await page.getByRole("button", { name: "Restart device" }).click();
  const calls = await page.evaluate(() => (window as any).dwCalls);
  expect(
    calls.some(
      (c: any) =>
        c.cmd === "operation" &&
        c.args.op === "start" &&
        c.args.id === "testchess" &&
        c.args.v?.restart === true,
    ),
  ).toBe(true);
});

test("Settings Delete All Data modal: 5 options, confirmation guard, and clean_uninstall IPC", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const w = window as any;
    w.uninstallCalls = [];
    w.confirmResult = false;
    w.__TAURI_INTERNALS__ = {
      invoke: async (cmd: string, args: any) => {
        w.uninstallCalls.push({ cmd, args });
        if (cmd === "plugin:dialog|message") return w.confirmResult ? "Ok" : "Cancel";
        if (cmd.startsWith("plugin:dialog|")) return w.confirmResult;
        if (cmd === "list_devices") return [];
        if (cmd === "list_profiles") return [];
        if (cmd === "get_config")
          return {
            sdk_path: "C:\\Users\\Admin\\AppData\\Local\\Android\\Sdk",
            devices_dir: "C:\\Users\\Admin\\AppData\\Local\\soalth\\devices",
            api_server_port: 8742,
            default_headless: false,
            auto_start_api: false,
            default_api_level: 35,
            default_abi: "x86_64",
            default_tag: "google_apis_playstore",
          };
        if (cmd === "studio" && args.op === "uninstall_plan")
          return {
            platform: "windows",
            runningDevices: 1,
            androidStudioDetected: false,
            items: {
              devices: {
                exists: true,
                path: "C:\\Users\\Admin\\AppData\\Local\\soalth\\devices",
                bytes: 2_684_354_560,
                count: 2,
                avdPointers: 2,
              },
              appData: {
                exists: true,
                paths: [
                  "C:\\Users\\Admin\\AppData\\Local\\soalth",
                  "C:\\Users\\Admin\\AppData\\Roaming\\soalth",
                ],
                bytes: 18_874_368,
              },
              systemImages: {
                exists: true,
                path: "C:\\Users\\Admin\\AppData\\Local\\Android\\Sdk\\system-images",
                bytes: 1_932_735_283,
                count: 1,
              },
              androidSdk: {
                exists: true,
                path: "C:\\Users\\Admin\\AppData\\Local\\Android\\Sdk",
                bytes: 3_435_973_836,
                sharedWarning: false,
              },
            },
          };
        if (cmd === "studio" && args.op === "clean_uninstall")
          return {
            removed: [
              "Stopped running emulators and ADB daemon",
              "Removed Soalth virtual devices (AVDs)",
              "Removed Android SDK",
              "Removed Soalth data, settings, and cache",
            ],
            warnings: [],
          };
        return null;
      },
    };
  });

  await page.setViewportSize({ width: 1180, height: 760 });
  await page.goto("/");
  await page.getByRole("button", { name: "Settings" }).click();
  await expect(page.getByRole("button", { name: "Install SDK" })).toBeVisible();
  await expect(page.getByRole("button", { name: "Delete All Data" })).toBeVisible();
  await expect(page.getByText(/Uninstall & Clean Up/i)).toHaveCount(0);
  await page.screenshot({ path: ".test-results/settings-sdk-and-delete.png" });

  await page.getByRole("button", { name: "Delete All Data" }).click();

  const dialog = page.getByRole("dialog", { name: "Delete All Data" });
  await expect(dialog).toBeVisible();
  await expect(dialog.getByText("5.72 GB")).toBeVisible();

  // Only the 5 data checkboxes exist (no Uninstall Soalth app & Registry option).
  const checkboxes = dialog.locator('input[type="checkbox"]');
  await expect(checkboxes).toHaveCount(5);
  for (let i = 0; i < 5; i++) {
    await expect(checkboxes.nth(i)).toBeChecked();
  }
  await expect(dialog.getByText(/Uninstall Soalth app/i)).toHaveCount(0);

  await page.screenshot({ path: ".test-results/delete-all-data-modal.png" });

  // 1. Declining confirmation must NOT run clean_uninstall.
  await dialog.getByRole("button", { name: "Delete All Data" }).click();
  const afterCancel = await page.evaluate(() => (window as any).uninstallCalls);
  expect(
    afterCancel.some((c: any) => c.cmd === "studio" && c.args.op === "clean_uninstall"),
  ).toBe(false);

  // 2. Accepting confirmation executes clean_uninstall cleanly without uninstallApp.
  await page.evaluate(() => {
    (window as any).confirmResult = true;
  });
  await dialog.getByRole("button", { name: "Delete All Data" }).click();
  await expect(dialog.getByText("Selected data deleted")).toBeVisible();

  const calls = await page.evaluate(() => (window as any).uninstallCalls);
  expect(
    calls.some(
      (c: any) =>
        c.cmd === "studio" &&
        c.args.op === "clean_uninstall" &&
        c.args.v?.removeDevices === true &&
        c.args.v?.removeAppData === true &&
        c.args.v?.removeAndroidSdk === true &&
        c.args.v?.uninstallApp === undefined,
    ),
  ).toBe(true);
});

test("Workspace 1-click Install Android SDK banner and direct tool installers", async ({
  page,
}) => {
  await page.addInitScript(() => {
    const w = window as any;
    w.sdkCalls = [];
    w.sdkInstalled = false;
    w.__TAURI_INTERNALS__ = {
      invoke: async (cmd: string, args: any = {}) => {
        w.sdkCalls.push({ cmd, args });
        if (cmd === "plugin:dialog|message") return "Ok";
        if (cmd.startsWith("plugin:dialog|")) return true;
        if (cmd === "list_devices") return [];
        if (cmd === "list_profiles") return [];
        if (cmd === "get_config")
          return {
            sdk_path: w.sdkInstalled
              ? "C:\\Users\\Admin\\AppData\\Local\\Android\\Sdk"
              : null,
            devices_dir: "C:\\Users\\Admin\\AppData\\Local\\soalth\\devices",
            api_server_port: 8742,
            default_headless: false,
            auto_start_api: false,
            default_api_level: 35,
            default_abi: "x86_64",
            default_tag: "google_apis_playstore",
            api_token: "slt_demo_token_1234",
          };
        if (cmd === "studio" && args.op === "info")
          return {
            abi: "x86_64",
            api: false,
            adb: w.sdkInstalled,
            repairTools: false,
            sdk: w.sdkInstalled,
            sdkPath: w.sdkInstalled
              ? "C:\\Users\\Admin\\AppData\\Local\\Android\\Sdk"
              : "",
            defaultSdkPath: "C:\\Users\\Admin\\AppData\\Local\\Android\\Sdk",
            emulator: w.sdkInstalled,
            free: 45_000_000_000,
            library: "C:\\Users\\Admin\\AppData\\Local\\soalth\\devices",
            mcpTools: 29,
            mcpResources: 4,
          };
        if (cmd === "studio" && args.op === "install_sdk") {
          w.sdkInstalled = true;
          return {
            sdkPath: "C:\\Users\\Admin\\AppData\\Local\\Android\\Sdk",
            installed: ["cmdline-tools;latest", "platform-tools", "emulator"],
          };
        }
        if (cmd === "studio")
          return {
            preferences: {},
            storage: [],
            images: [],
            backups: [],
            history: [],
          }[args.op];
        return null;
      },
    };
  });

  await page.setViewportSize({ width: 1180, height: 760 });
  await page.goto("/");
  await page.getByRole("button", { name: "Workspace" }).click();

  await expect(page.getByText("Android SDK setup required")).toBeVisible();
  const installSdkBtn = page.getByRole("button", { name: "Install Android SDK" });
  await expect(installSdkBtn).toBeVisible();
  await expect(installSdkBtn).toBeEnabled();
  await expect(page.getByRole("button", { name: "Install cmdline-tools" })).toBeEnabled();
  await expect(page.getByRole("button", { name: "Install platform-tools" })).toBeEnabled();
  await expect(page.getByRole("button", { name: "Install emulator" })).toBeEnabled();

  await page.screenshot({ path: ".test-results/workspace-sdk-install-dark.png" });
  await page.getByTitle("Theme").click();
  await page.waitForTimeout(150);
  await page.screenshot({ path: ".test-results/workspace-sdk-install-light.png" });
  await page.getByTitle("Theme").click();

  await installSdkBtn.click();
  await expect(page.getByText("Android SDK setup required")).toHaveCount(0);
  await expect(page.locator(".ws-kpi-value").filter({ hasText: "Ready" })).toBeVisible();

  const calls = await page.evaluate(() => (window as any).sdkCalls);
  expect(
    calls.some((c: any) => c.cmd === "studio" && c.args.op === "install_sdk"),
  ).toBe(true);
});

test("Live 60 FPS Host GPU stream (SLGR): Display tab and Detached Popup telemetry, low latency, and zero scrollbars", async ({
  page,
}) => {
  const dispW = 270;
  const dispH = 600;
  const natW = 1080;
  const natH = 2400;
  const pixelBytes = dispW * dispH * 4;

  // Pre-build 4 distinct animated Android-style RGBA frames for zero-overhead 60 FPS streaming.
  const frames = [0, 1, 2, 3].map((idx) => {
    const pkt = Buffer.allocUnsafe(24 + pixelBytes);
    pkt.write("SLGR", 0, "ascii");
    pkt.writeUInt32LE(natW, 4);
    pkt.writeUInt32LE(natH, 8);
    pkt.writeUInt32LE(dispW, 12);
    pkt.writeUInt32LE(dispH, 16);
    pkt.writeUInt32LE(pixelBytes, 20);
    let p = 24;
    for (let y = 0; y < dispH; y++) {
      const isStatusBar = y < 26;
      const isCard = y >= 90 + idx * 14 && y < 190 + idx * 14;
      const isNav = y > dispH - 22;
      for (let x = 0; x < dispW; x++) {
        let r = 236,
          g = 238,
          b = 243;
        if (isStatusBar || isNav) {
          r = 22;
          g = 24;
          b = 28;
        } else if (isCard && x > 18 && x < dispW - 18) {
          r = 232;
          g = 93;
          b = 58;
        }
        pkt[p++] = r;
        pkt[p++] = g;
        pkt[p++] = b;
        pkt[p++] = 255;
      }
    }
    return pkt;
  });

  const activeTimers = new Set<ReturnType<typeof setInterval>>();
  const server = http.createServer((req, res) => {
    if (req.method === "OPTIONS") {
      res.writeHead(204, { "Access-Control-Allow-Origin": "*" });
      res.end();
      return;
    }
    res.writeHead(200, {
      "Content-Type": "application/octet-stream",
      "Cache-Control": "no-store",
      "Access-Control-Allow-Origin": "*",
    });
    let seq = 0;
    res.write(frames[seq++ % frames.length]);
    const timer = setInterval(() => {
      if (res.writableEnded || res.destroyed) {
        clearInterval(timer);
        activeTimers.delete(timer);
        return;
      }
      res.write(frames[seq++ % frames.length]);
    }, 16);
    activeTimers.add(timer);
    req.on("close", () => {
      clearInterval(timer);
      activeTimers.delete(timer);
    });
  });

  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const addr = server.address();
  const streamPort = typeof addr === "object" && addr ? addr.port : 0;
  const streamUrl = `http://127.0.0.1:${streamPort}`;

  try {
    await page.addInitScript((url) => {
      (window as any).__TAURI_INTERNALS__ = {
        invoke: async (cmd: string, args: any = {}) => {
          if (cmd === "list_devices")
            return [
              {
                id: "pixel_gpu",
                display_name: "Pixel_9_Pro",
                status: "running",
                port: 5554,
                api_level: 35,
                profile: "Pixel 9 Pro",
              },
            ];
          if (cmd === "get_config")
            return {
              default_abi: "x86_64",
              default_tag: "google_apis_playstore",
              default_api_level: 35,
              api_server_port: 8742,
              api_token: "slt_live_test",
            };
          if (cmd === "list_profiles") return [];
          if (cmd === "studio" && args.op === "stream_info")
            return { url, token: "test_gpu_tok" };
          if (cmd === "studio" && args.op === "stats")
            return { cpu: 18, ram: 1420, total: 3072 };
          if (cmd === "studio" && args.op === "resources")
            return { ram_mb: 3072, cpu_cores: 4, gpu_mode: "host", gpu_enabled: true };
          if (cmd === "studio" && args.op === "info")
            return {
              sdk: "/sdk",
              ready: true,
              cli: true,
              adb: true,
              emulator: true,
              abi: "x86_64",
              free_bytes: 50_000_000_000,
            };
          if (cmd === "studio" && args.op === "input") return "OK";
          return null;
        },
      };
    }, streamUrl);

    // 1. In-app Display tab live GPU 60 FPS stream
    await page.setViewportSize({ width: 1200, height: 760 });
    await page.goto("/");
    await page.getByRole("button", { name: "Devices" }).click();
    await page.locator(".device-card").filter({ hasText: "Pixel_9_Pro" }).click();
    await page.getByRole("button", { name: "Display", exact: true }).click();
    await expect(page.locator(".disp-engine-chip.gpu")).toHaveText("GPU");
    await expect(page.locator(".disp-bar")).toContainText("1080 × 2400 · Portrait");
    await expect(page.locator(".disp-bar")).toContainText(/\d+\s*FPS/);
    // Wait ~900ms so the 1s sliding FPS window fills up cleanly.
    await page.waitForTimeout(900);
    const barText = (await page.locator(".disp-bar").textContent()) || "";
    const fpsMatch = barText.match(/(\d+)\s*FPS/);
    const msMatch = barText.match(/(\d+)\s*ms/);
    expect(Number(fpsMatch?.[1] || 0)).toBeGreaterThanOrEqual(20);
    expect(Number(msMatch?.[1] || 999)).toBeLessThan(120);
    await page.screenshot({ path: ".test-results/display-tab-gpu-60fps.png" });

    // 2. Detached Display Popup live GPU 60 FPS stream (dark + light, zero scrollbars)
    await page.setViewportSize({ width: 396, height: 756 });
    await page.goto("/?window=display&id=pixel_gpu&name=Pixel_9_Pro&port=5554");
    await expect(page.locator(".dw-telemetry.gpu")).toBeVisible();
    await page.waitForTimeout(900);
    const popupTelemetry = (await page.locator(".dw-telemetry.gpu").textContent()) || "";
    expect(popupTelemetry).toMatch(/GPU · \d+ FPS · \d+ms/);
    const popupFps = Number(popupTelemetry.match(/(\d+)\s*FPS/)?.[1] || 0);
    expect(popupFps).toBeGreaterThanOrEqual(20);

    const overflow = await page.evaluate(() => ({
      scrollH: document.documentElement.scrollHeight,
      clientH: document.documentElement.clientHeight,
      scrollW: document.documentElement.scrollWidth,
      clientW: document.documentElement.clientWidth,
    }));
    expect(overflow.scrollH).toBeLessThanOrEqual(overflow.clientH);
    expect(overflow.scrollW).toBeLessThanOrEqual(overflow.clientW);
    await page.screenshot({ path: ".test-results/display-popup-gpu-dark.png" });

    await page.evaluate(() => {
      localStorage.theme = "light";
      window.dispatchEvent(new StorageEvent("storage", { key: "theme", newValue: "light" }));
    });
    await page.waitForTimeout(150);
    await page.screenshot({ path: ".test-results/display-popup-gpu-light.png" });
  } finally {
    for (const t of activeTimers) clearInterval(t);
    server.close();
  }
});

test("Direct Android touch accuracy (Display Tab, Detached Popup, letterboxed box), strict FIFO order, and honest input RTT", async ({
  page,
}) => {
  const dispW = 270;
  const dispH = 600;
  const natW = 1080;
  const natH = 2400;
  const pixelBytes = dispW * dispH * 4;

  // Build an SLGR frame with visible Android home grid & bottom dock icons for visual inspection.
  const pkt = Buffer.allocUnsafe(24 + pixelBytes);
  pkt.write("SLGR", 0, "ascii");
  pkt.writeUInt32LE(natW, 4);
  pkt.writeUInt32LE(natH, 8);
  pkt.writeUInt32LE(dispW, 12);
  pkt.writeUInt32LE(dispH, 16);
  pkt.writeUInt32LE(pixelBytes, 20);
  let p = 24;
  for (let y = 0; y < dispH; y++) {
    const isStatus = y < 24;
    const isDock = y >= Math.round(dispH * 0.88) && y <= Math.round(dispH * 0.96);
    const isCenterTarget = Math.abs(y - dispH / 2) < 18;
    for (let x = 0; x < dispW; x++) {
      let r = 24,
        g = 28,
        b = 36;
      if (isStatus) {
        r = 12;
        g = 14;
        b = 18;
      } else if (isDock && Math.abs(x - dispW / 2) < 22) {
        r = 232;
        g = 93;
        b = 58;
      } else if (isCenterTarget && Math.abs(x - dispW / 2) < 18) {
        r = 66;
        g = 184;
        b = 131;
      }
      pkt[p++] = r;
      pkt[p++] = g;
      pkt[p++] = b;
      pkt[p++] = 255;
    }
  }

  const receivedInputs: string[] = [];
  let simulatedInputDelayMs = 0;
  const activeTimers = new Set<ReturnType<typeof setInterval>>();

  const server = http.createServer((req, res) => {
    if (req.method === "OPTIONS") {
      res.writeHead(204, {
        "Access-Control-Allow-Origin": "*",
        "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
        "Access-Control-Allow-Headers": "*",
        "Access-Control-Expose-Headers": "X-Input-Engine",
      });
      res.end();
      return;
    }
    if (req.method === "POST" && req.url?.startsWith("/input/")) {
      const chunks: Buffer[] = [];
      req.on("data", (c) => chunks.push(c));
      req.on("end", () => {
        const cmd = Buffer.concat(chunks).toString("utf8").trim();
        receivedInputs.push(cmd);
        const finish = () => {
          res.writeHead(200, {
            "Access-Control-Allow-Origin": "*",
            "Access-Control-Expose-Headers": "X-Input-Engine",
            "X-Input-Engine": "grpc",
            "Content-Length": "2",
          });
          res.end("OK");
        };
        if (simulatedInputDelayMs > 0) {
          setTimeout(finish, simulatedInputDelayMs);
        } else {
          finish();
        }
      });
      return;
    }
    res.writeHead(200, {
      "Content-Type": "application/octet-stream",
      "Cache-Control": "no-store",
      "Access-Control-Allow-Origin": "*",
    });
    res.write(pkt);
    const timer = setInterval(() => {
      if (res.writableEnded || res.destroyed) {
        clearInterval(timer);
        activeTimers.delete(timer);
        return;
      }
      res.write(pkt);
    }, 50);
    activeTimers.add(timer);
    req.on("close", () => {
      clearInterval(timer);
      activeTimers.delete(timer);
    });
  });

  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const addr = server.address();
  const streamPort = typeof addr === "object" && addr ? addr.port : 0;
  const streamUrl = `http://127.0.0.1:${streamPort}`;

  const parseTouch = (cmd: string) => {
    const parts = cmd.split(/\s+/);
    return {
      kind: parts[0],
      x: Number(parts[1]),
      y: Number(parts[2]),
      w: Number(parts[3]),
      h: Number(parts[4]),
    };
  };

  try {
    await page.addInitScript((url) => {
      (window as any).__TAURI_INTERNALS__ = {
        invoke: async (cmd: string, args: any = {}) => {
          if (cmd === "list_devices")
            return [
              {
                id: "pixel_touch",
                display_name: "Pixel_9_Pro",
                status: "running",
                port: 5554,
                api_level: 35,
                profile: "Pixel 9 Pro",
              },
            ];
          if (cmd === "get_config")
            return {
              default_abi: "x86_64",
              default_tag: "google_apis_playstore",
              default_api_level: 35,
              api_server_port: 8742,
              api_token: "slt_touch_test",
            };
          if (cmd === "list_profiles") return [];
          if (cmd === "studio" && args.op === "stream_info")
            return { url, token: "touch_tok_1" };
          if (cmd === "studio" && args.op === "stats")
            return { cpu: 12, ram: 1200, total: 3072 };
          if (cmd === "studio" && args.op === "resources")
            return { ram_mb: 3072, cpu_cores: 4, gpu_mode: "host", gpu_enabled: true };
          if (cmd === "studio" && args.op === "info")
            return {
              sdk: "/sdk",
              ready: true,
              cli: true,
              adb: true,
              emulator: true,
              abi: "x86_64",
              free_bytes: 50_000_000_000,
            };
          return null;
        },
      };
    }, streamUrl);

    // 1. Open Display Tab and click exact positions: top-left (10%, 10%), center (50%, 50%), dock (50%, 92%).
    await page.setViewportSize({ width: 1200, height: 760 });
    await page.goto("/");
    await page.getByRole("button", { name: "Devices" }).click();
    await page.locator(".device-card").filter({ hasText: "Pixel_9_Pro" }).click();
    await page.getByRole("button", { name: "Display", exact: true }).click();
    const canvas = page.locator(".disp-chassis canvas");
    await expect(canvas).toBeVisible();
    await expect(page.locator(".disp-bar")).toContainText("1080 × 2400 · Portrait");
    await expect
      .poll(async () => {
        const b = await canvas.boundingBox();
        return b && b.height > 350 ? Math.abs(b.width / b.height - 1080 / 2400) : 99;
      })
      .toBeLessThan(0.03);

    const box = (await canvas.boundingBox())!;
    expect(box.width).toBeGreaterThan(150);
    expect(box.height).toBeGreaterThan(350);

    const targets = [
      { fx: 0.1, fy: 0.1, expX: Math.round(0.1 * 1079), expY: Math.round(0.1 * 2399) },
      { fx: 0.5, fy: 0.5, expX: Math.round(0.5 * 1079), expY: Math.round(0.5 * 2399) },
      { fx: 0.5, fy: 0.92, expX: Math.round(0.5 * 1079), expY: Math.round(0.92 * 2399) },
    ];

    for (const t of targets) {
      receivedInputs.length = 0;
      await page.mouse.click(box.x + box.width * t.fx, box.y + box.height * t.fy);
      await expect.poll(() => receivedInputs.length).toBeGreaterThanOrEqual(2);
      const downEv = parseTouch(receivedInputs[0]);
      const upEv = parseTouch(receivedInputs[receivedInputs.length - 1]);
      expect(downEv.kind).toBe("down");
      expect(upEv.kind).toBe("up");
      expect(downEv.w).toBe(1080);
      expect(downEv.h).toBe(2400);
      // 1 CSS px on a ~455px canvas maps to ~5.3 Android px on a 2400px display.
      expect(Math.abs(downEv.x - t.expX)).toBeLessThanOrEqual(6);
      expect(Math.abs(downEv.y - t.expY)).toBeLessThanOrEqual(6);
      expect(Math.abs(upEv.x - t.expX)).toBeLessThanOrEqual(6);
      expect(Math.abs(upEv.y - t.expY)).toBeLessThanOrEqual(6);
    }

    // 2. Force severe vertical letterboxing (140x440 CSS box with 270x600 object-fit: contain).
    // Painted media is 140x311.11 centered vertically => 64.44px black bar at top & bottom.
    await page.evaluate(() => {
      const c = document.querySelector(".disp-chassis canvas") as HTMLCanvasElement;
      c.style.aspectRatio = "auto";
      c.style.width = "140px";
      c.style.height = "440px";
      c.style.maxHeight = "440px";
    });
    const lbBox = (await canvas.boundingBox())!;
    const mediaH = lbBox.width / (dispW / dispH); // 311.11px
    const barTop = (lbBox.height - mediaH) / 2; // 64.44px

    // Clicking in the top black letterbox bar must NOT fire a bogus Android touch.
    receivedInputs.length = 0;
    await page.mouse.click(lbBox.x + lbBox.width * 0.5, lbBox.y + 15);
    await page.waitForTimeout(100);
    expect(receivedInputs.length).toBe(0);

    // Clicking the bottom dock icon (fy = 0.92 inside the painted screen) must hit y ≈ 2207, NOT ~1912!
    receivedInputs.length = 0;
    await page.mouse.click(lbBox.x + lbBox.width * 0.5, lbBox.y + barTop + mediaH * 0.92);
    await expect.poll(() => receivedInputs.length).toBeGreaterThanOrEqual(2);
    const lbDown = parseTouch(receivedInputs[0]);
    expect(Math.abs(lbDown.x - 540)).toBeLessThanOrEqual(8);
    expect(Math.abs(lbDown.y - Math.round(0.92 * 2399))).toBeLessThanOrEqual(8);

    // Restore aspect ratio for screenshot + drag + honest RTT latency check.
    await page.evaluate(() => {
      const c = document.querySelector(".disp-chassis canvas") as HTMLCanvasElement;
      c.style.width = "";
      c.style.height = "";
      c.style.maxHeight = "";
      c.style.aspectRatio = "1080 / 2400";
    });
    const cleanBox = (await canvas.boundingBox())!;

    // 3. Real drag gesture must arrive in strict FIFO order (down -> move(s) -> up).
    receivedInputs.length = 0;
    await page.mouse.move(cleanBox.x + cleanBox.width * 0.5, cleanBox.y + cleanBox.height * 0.8);
    await page.mouse.down();
    await page.mouse.move(cleanBox.x + cleanBox.width * 0.5, cleanBox.y + cleanBox.height * 0.5, {
      steps: 4,
    });
    await page.mouse.move(cleanBox.x + cleanBox.width * 0.5, cleanBox.y + cleanBox.height * 0.25, {
      steps: 4,
    });
    await page.mouse.up();
    await expect.poll(() => receivedInputs.some((c) => c.startsWith("up "))).toBe(true);
    expect(receivedInputs[0].startsWith("down ")).toBe(true);
    expect(receivedInputs[receivedInputs.length - 1].startsWith("up ")).toBe(true);
    const dragStart = parseTouch(receivedInputs[0]);
    const dragEnd = parseTouch(receivedInputs[receivedInputs.length - 1]);
    expect(dragStart.y).toBeGreaterThan(dragEnd.y + 800);

    // 4. Honest latency check: inject 28ms backend delay -> telemetry chip MUST report >= 22ms (never fake 4ms).
    simulatedInputDelayMs = 28;
    receivedInputs.length = 0;
    await page.mouse.click(cleanBox.x + cleanBox.width * 0.5, cleanBox.y + cleanBox.height * 0.5);
    await expect
      .poll(async () => {
        const txt = (await page.locator('[data-latency-kind="input"]').textContent()) || "";
        return Number(txt.match(/(\d+)/)?.[1] || 0);
      })
      .toBeGreaterThanOrEqual(22);
    await page.screenshot({ path: ".test-results/display-touch-accuracy-tab.png" });

    // 5. Detached Display Popup: verify exact click accuracy at wide viewport + honest telemetry!
    simulatedInputDelayMs = 0;
    await page.setViewportSize({ width: 640, height: 560 });
    await page.goto("/?window=display&id=pixel_touch&name=Pixel_9_Pro&port=5554");
    const popupCanvas = page.locator(".disp-chassis canvas");
    await expect(popupCanvas).toBeVisible();
    const pbox = (await popupCanvas.boundingBox())!;

    receivedInputs.length = 0;
    await page.mouse.click(pbox.x + pbox.width * 0.5, pbox.y + pbox.height * 0.92);
    await expect.poll(() => receivedInputs.length).toBeGreaterThanOrEqual(2);
    const pDown = parseTouch(receivedInputs[0]);
    expect(Math.abs(pDown.x - 540)).toBeLessThanOrEqual(5);
    expect(Math.abs(pDown.y - Math.round(0.92 * 2399))).toBeLessThanOrEqual(5);
    await expect(page.locator(".dw-telemetry.gpu")).toContainText(/Touch \d+ms/);
    await page.screenshot({ path: ".test-results/display-touch-accuracy-popup.png" });
  } finally {
    for (const t of activeTimers) clearInterval(t);
    server.close();
  }
});

test("modern SDK API 36.1/37/38 options and external emulator sync panel", async ({ page }) => {
  await page.addInitScript(() => {
    const devices: any[] = [];
    let externalAvds = [
      {
        name: "Chess",
        avd_name: "Chess",
        path: "C:\\Users\\ADMIN\\.android\\avd\\Chess.avd",
        api_level: 36,
        port: 5554,
        status: "running",
      },
    ];
    const extCalls: any[] = [];
    Object.assign(window, {
      extCalls,
      __TAURI_INTERNALS__: {
        invoke: async (cmd: string, args: any = {}) => {
          extCalls.push({ cmd, args });
          if (cmd === "list_devices") return devices;
          if (cmd === "get_config")
            return {
              sdk_path: "C:\\Android\\Sdk",
              devices_dir: "C:\\Users\\ADMIN\\AppData\\Roaming\\soalth\\devices",
              api_server_port: 8080,
              default_headless: false,
              auto_start_api: true,
              default_abi: "x86_64",
              default_tag: "google_apis",
              default_api_level: 37,
            };
          if (cmd === "list_profiles")
            return [{ name: "Google Pixel 9 Pro", brand: "Google", model: "Pixel 9 Pro", manufacturer: "Google", device: "caiman", fingerprint: "google/caiman/caiman:16/BP2A/1:user/release-keys", dpi: 480, resolution_w: 1280, resolution_h: 2856 }];
          if (cmd === "list_available_images_cmd")
            return [
              { api_level: 38, api_id: "38.0-beta2", abi: "x86_64", tag: "google_apis_ps16k", description: "16 KB Page Size Google APIs Intel x86_64 Atom System Image", installed: false },
              { api_level: 37, api_id: "37.2", abi: "x86_64", tag: "google_apis", description: "Google APIs Intel x86_64 Atom System Image", installed: true },
              { api_level: 37, api_id: "37.2", abi: "x86_64", tag: "google_apis_playstore_ps16k", description: "16 KB Page Size Google Play Intel x86_64 Atom System Image", installed: false },
              { api_level: 36, api_id: "36.1", abi: "x86_64", tag: "google_apis", description: "Google APIs Intel x86_64 Atom System Image", installed: false },
            ];
          if (cmd === "studio") {
            if (args.op === "external_emulators") return externalAvds;
            if (args.op === "stop_external") {
              externalAvds = externalAvds.map((e) => ({ ...e, port: 0, status: "stopped" }));
              return { stopped: args.v?.port };
            }
            if (args.op === "info")
              return {
                abi: "x86_64",
                sdk: true,
                adb: true,
                emulator: true,
                free: 50_000_000_000,
                recommendedCpu: 4,
              };
            if (args.op === "preferences") return {};
            return [];
          }
          if (cmd === "operation" && args.op === "import") {
            const dev = {
              id: "chess",
              display_name: args.v?.name || "Chess",
              avd_name: "soalth_chess",
              api_level: 36,
              status: "stopped",
              port: 0,
              root_enabled: false,
              adb_enabled: true,
              created_at: "2026-12-28",
            };
            devices.push(dev);
            externalAvds = [];
            return dev;
          }
          if (cmd === "plugin:dialog|confirm") return true;
          return null;
        },
      },
    });
  });

  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto("/");

  // 1. Even with 0/0 managed devices, running external emulator is immediately surfaced!
  await expect(page.locator(".external-avd-banner")).toContainText("External emulator running outside Soalth");
  await expect(page.locator(".external-avd-banner")).toContainText("Chess");
  await expect(page.locator(".external-avd-banner")).toContainText("emulator-5554");
  await expect(page.locator(".external-avd-card")).toContainText("Chess");
  await page.screenshot({ path: ".test-results/external-sync-dark.png" });

  // Light theme visual check
  await page.getByRole("button", { name: "Theme" }).click();
  await page.screenshot({ path: ".test-results/external-sync-light.png" });
  await page.getByRole("button", { name: "Theme" }).click();

  // 2. Open Settings -> verify API 38 Beta & API 37 + 16 KB page-size tags exist
  await page.locator('button[title="Settings"]').click();
  const settingsSelects = page.locator(".settings-panel select");
  await expect(settingsSelects.nth(0)).toContainText("Android 18 Beta (API 38)");
  await expect(settingsSelects.nth(0)).toContainText("Android 17 (API 37)");
  await expect(settingsSelects.nth(2)).toContainText("Google APIs (16 KB Page Size)");
  await page.locator('.settings-panel button[aria-label="Close settings"]').click();

  // 3. Open Create Wizard -> Step 1 -> verify API 38.0-beta2, 37.2, 36.1 & 16 KB variant labels
  await page.getByRole("button", { name: "New device" }).first().click();
  await page.locator(".modal").getByRole("button", { name: /Next/i }).click();
  const apiSelect = page.locator(".modal select").first();
  await expect(apiSelect).toContainText("API 38.0-beta2 · Android 18 Beta 2");
  await expect(apiSelect).toContainText("API 37.2 · Android 17.2 (Installed)");
  await expect(apiSelect).toContainText("API 36.1 · Android 16.1");
  await apiSelect.selectOption("38.0-beta2");
  const variantSelect = page.locator(".modal select").nth(2);
  await expect(variantSelect).toContainText("Google APIs (16 KB Page Size)");
  await page.screenshot({ path: ".test-results/wizard-modern-sdk.png" });
  await page.locator('.modal button[aria-label="Close"]').click();

  // 4. Stop & Import external emulator -> moves cleanly into managed library!
  await page.locator(".external-avd-banner .btn-primary").click();
  await expect(page.locator(".device-card")).toHaveCount(1);
  await expect(page.locator(".device-card")).toContainText("Chess");
  await expect(page.locator(".external-avd-banner")).toHaveCount(0);
});

test("Rapid typing preserves strict FIFO order, Ctrl shortcuts forward keycombo, and clicks interrupt scroll bursts", async ({
  page,
}) => {
  const received: { kind: string; body: string }[] = [];
  const server = http.createServer((req, res) => {
    if (req.method === "OPTIONS") {
      res.writeHead(204, {
        "Access-Control-Allow-Origin": "*",
        "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
        "Access-Control-Allow-Headers": "*",
        "Access-Control-Expose-Headers": "X-Input-Engine",
      });
      res.end();
      return;
    }
    if (req.method === "POST" && (req.url?.startsWith("/input/") || req.url?.startsWith("/text/"))) {
      const kind = req.url.startsWith("/text/") ? "text" : "input";
      const chunks: Buffer[] = [];
      req.on("data", (c: Buffer) => chunks.push(c));
      req.on("end", () => {
        const body = Buffer.concat(chunks).toString("utf8");
        // Deliberately slower /text/ & scroll responses to expose any out-of-order race.
        const delay = kind === "text" || body.startsWith("scroll ") ? 35 : 5;
        setTimeout(() => {
          received.push({ kind, body });
          res.writeHead(200, {
            "Access-Control-Allow-Origin": "*",
            "Access-Control-Expose-Headers": "X-Input-Engine",
            "X-Input-Engine": kind === "text" ? "adb" : "grpc",
            "Content-Length": "2",
          });
          res.end("OK");
        }, delay);
      });
      return;
    }
    res.writeHead(200, {
      "Content-Type": "application/octet-stream",
      "Cache-Control": "no-store",
      "Access-Control-Allow-Origin": "*",
    });
    // Send one tiny 60x120 SLGR frame so canvas becomes live.
    const w = 60;
    const h = 120;
    const px = w * h * 4;
    const pkt = Buffer.alloc(24 + px, 0x44);
    pkt.write("SLGR", 0, "ascii");
    pkt.writeUInt32LE(1080, 4);
    pkt.writeUInt32LE(2400, 8);
    pkt.writeUInt32LE(w, 12);
    pkt.writeUInt32LE(h, 16);
    pkt.writeUInt32LE(px, 20);
    res.write(pkt);
    req.on("close", () => res.end());
  });

  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", () => resolve()));
  const port = (server.address() as { port: number }).port;
  const streamUrl = `http://127.0.0.1:${port}`;

  try {
    await page.addInitScript((url: string) => {
      (window as any).__TAURI_INTERNALS__ = {
        invoke: async (cmd: string, args: any = {}) => {
          if (cmd === "list_devices") {
            return [
              {
                id: "fifo_dev",
                display_name: "Pixel_FIFO",
                status: "running",
                port: 5554,
                api_level: 35,
                profile: "Pixel 9 Pro",
              },
            ];
          }
          if (cmd === "studio" && args.op === "stream_info") return { url, token: "tok" };
          if (cmd === "studio" && args.op === "preferences") return {};
          if (cmd === "studio" && args.op === "external_emulators") return [];
          if (cmd === "studio" && args.op === "stats") return { cpu: 10, ram: 1024, total: 4096 };
          if (cmd === "studio" && args.op === "info")
            return { sdk: true, adb: true, emulator: true, abi: "x86_64", free: 50e9 };
          return [];
        },
      };
    }, streamUrl);

    await page.setViewportSize({ width: 1200, height: 760 });
    await page.goto("/");
    await page.locator(".device-card").first().click();
    await page.getByRole("button", { name: "Display", exact: true }).click();
    const canvas = page.locator(".disp-chassis canvas");
    await expect(canvas).toBeVisible();
    const box = (await canvas.boundingBox())!;

    // Focus stage via click, then clear recorded events.
    await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
    await page.waitForTimeout(80);
    received.length = 0;

    // 1. Rapid mixed typing ("hi" + Space + "ok" + Enter) must arrive in exact FIFO order.
    await page.keyboard.press("h");
    await page.keyboard.press("i");
    await page.keyboard.press("Space");
    await page.keyboard.press("o");
    await page.keyboard.press("k");
    await page.keyboard.press("Enter");
    // 2. Ctrl+A must forward keycombo KEYCODE_A 4096 instead of raw "a" text.
    await page.keyboard.press("Control+a");
    await page.waitForTimeout(350);

    let typed = "";
    for (const ev of received) {
      if (ev.kind === "text") typed += ev.body;
      else if (ev.body === "keyevent KEYCODE_SPACE") typed += " ";
      else if (ev.body === "keyevent KEYCODE_ENTER") typed += "\n";
    }
    expect(typed).toBe("hi ok\n");
    expect(received.some((e) => e.kind === "input" && e.body === "keycombo KEYCODE_A 4096")).toBe(
      true,
    );

    // 3. Scroll burst coalesces into fewer requests and immediate click drops stale scrolls.
    received.length = 0;
    await page.mouse.move(box.x + box.width / 2, box.y + box.height / 2);
    for (let i = 0; i < 12; i++) {
      await page.mouse.wheel(0, 120);
      await page.waitForTimeout(8);
    }
    await page.mouse.click(box.x + box.width / 2, box.y + box.height / 2);
    await page.waitForTimeout(150);

    const scrollCount = received.filter((e) => e.body.startsWith("scroll ")).length;
    const downIdx = received.findIndex((e) => e.body.startsWith("down "));
    expect(scrollCount).toBeLessThan(12);
    expect(downIdx).toBeGreaterThanOrEqual(0);
  } finally {
    server.close();
  }
});





