// Portable launcher.ini & game-dir.txt store, universal PC hardware profiles, and Larp launch builder.
// C# 5 compatible (.NET Framework 4.0 csc.exe). GPL-3.0-or-later.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO;
using System.Reflection;
using System.Text;

namespace LarpLauncher
{
    class LauncherConfig
    {
        readonly string rootDir;
        readonly string iniPath;
        readonly string gameDirFile;
        readonly Dictionary<string, string> values = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);
        bool hadExistingIni;

        public static readonly OptionDef[] GraphicsOptions = new OptionDef[]
        {
            // Display
            new OptionDef(
                "console", "Display", "Console Profile", "--console",
                "Selects the Xbox Series hardware profile reported to the title. Series X uses higher render targets and pools (12 GB+ VRAM); Series S lowers VRAM pressure for 6-10 GB GPUs.",
                new string[] { "series-x", "series-s" },
                new string[] { "Xbox Series X", "Xbox Series S" },
                "series-x", ""
            ),
            new OptionDef(
                "resolution", "Display", "Output Resolution", "LARP_RESOLUTION",
                "Sets the startup output resolution. Leave on Default to keep the title or settings.ini resolution. Ultrawide presets apply to supported retail builds.",
                new string[] { "default", "1280x720", "1664x936", "1920x1080", "2560x1440", "3840x2160", "3440x1440", "5120x1440" },
                new string[] { "Default (F10 / ini)", "1280 x 720 (720p)", "1664 x 936 (936p)", "1920 x 1080 (1080p)", "2560 x 1440 (1440p)", "3840 x 2160 (4K)", "3440 x 1440 (21:9)", "5120 x 1440 (32:9)" },
                "default", ""
            ),
            new OptionDef(
                "display_mode", "Display", "Display Mode", "LARP_DISPLAY_MODE",
                "Default leaves display mode to settings.ini (F10). Pick Borderless or Windowed to override on startup; Alt+Enter toggles live in-game.",
                new string[] { "default", "borderless", "windowed" },
                new string[] { "Default (F10 / Borderless)", "Borderless", "Windowed" },
                "default", ""
            ),
            new OptionDef(
                "frame_rate", "Display", "Frame Rate Cap", "LARP_FRAME_RATE",
                "Overrides the title frame-rate cap. Default leaves it to F10 / settings.ini; Uncapped (1000) pairs well with Frame Generation + Reflex.",
                new string[] { "default", "30", "40", "60", "90", "120", "144", "1000" },
                new string[] { "Default (F10 menu)", "30 FPS", "40 FPS", "60 FPS", "90 FPS", "120 FPS", "144 FPS", "Uncapped (1000)" },
                "default", ""
            ),
            new OptionDef(
                "no_tearing", "Display", "VRR / Tearing Control", "LARP_NO_TEARING",
                "Allow Tearing enables low-latency G-Sync / FreeSync presentation. Disable Tearing only if you see a horizontal tear line in borderless mode.",
                new string[] { "0", "1" },
                new string[] { "Allow Tearing (VRR)", "Disable Tearing" },
                "0", ""
            ),
            new OptionDef(
                "hdr", "Display", "HDR10 Output", "LARP_HDR",
                "Enables native HDR10 PQ output when Windows HDR is active on your display.",
                new string[] { "0", "1" },
                new string[] { "Off (SDR)", "On (HDR10)" },
                "0", ""
            ),

            // Upscaling & FG
            new OptionDef(
                "upscaler", "Upscaling & FG", "Upscaler", "LARP_UPSCALER",
                "Chooses NVIDIA DLSS, AMD FSR, DittoSR, or Off. Leave on Default (F10 menu) to switch live in-game and save to settings.ini.",
                new string[] { "default", "dlss", "fsr", "dittosr", "off" },
                new string[] { "Default (F10 menu)", "NVIDIA DLSS", "AMD FSR", "DittoSR", "Off (Title TAAU)" },
                "default", ""
            ),
            new OptionDef(
                "upscaler_scale", "Upscaling & FG", "Upscaler Quality", "LARP_UPSCALER_SCALE",
                "Internal render resolution for DLSS/FSR. Quality (0.67x) maximizes edge clarity; Balanced (0.58x) balances FPS and sharpness; Performance (0.50x) maximizes FPS on 6-8 GB GPUs.",
                new string[] { "default", "native", "ultra quality", "quality", "balanced", "performance", "ultra performance" },
                new string[] { "Default (F10 menu)", "Native / DLAA (1.0x)", "Ultra Quality (0.77x)", "Quality (0.67x)", "Balanced (0.58x)", "Performance (0.50x)", "Ultra Perf (0.33x)" },
                "default", ""
            ),
            new OptionDef(
                "sharpening", "Upscaling & FG", "Upscaler Sharpening", "LARP_SHARPENING",
                "Applies NVIDIA Image Scaling (under DLSS) or FSR RCAS sharpening. Default leaves it to F10; Off avoids edge ringing on foliage and volumetric fog.",
                new string[] { "default", "off", "0.1", "0.2", "0.4", "0.6", "0.8", "1" },
                new string[] { "Default (F10 menu)", "Off (Cleanest AA)", "0.1 (Subtle)", "0.2", "0.4", "0.6", "0.8", "1.0" },
                "default", ""
            ),
            new OptionDef(
                "dlss_preset", "Upscaling & FG", "DLSS Render Preset", "LARP_DLSS_PRESET",
                "Selects the DLSS AI model preset on NVIDIA GPUs. Preset K (Transformer v1) offers the cleanest edges and volumetric fog on RTX 40/50; Preset E (CNN) is fastest on RTX 20/30; Preset M targets Performance mode.",
                new string[] { "default", "K", "J", "M", "E" },
                new string[] { "Default (Runtime)", "Preset K (Cleanest AA)", "Preset J (Smooth)", "Preset M (Perf Transformer)", "Preset E (Fastest CNN)" },
                "default", "NVIDIA"
            ),
            new OptionDef(
                "frame_generation", "Upscaling & FG", "Frame Generation", "LARP_FRAME_GENERATION",
                "Generates intermediate frames (2x-4x on RTX 40/50 with DLSS-G, 2x with FSR or MVFG on any GPU). Leave on Default to toggle live in F10.",
                new string[] { "default", "off", "2x", "3x", "4x" },
                new string[] { "Default (F10 menu)", "Off", "2x", "3x (MFG)", "4x (MFG)" },
                "default", ""
            ),
            new OptionDef(
                "frame_generator", "Upscaling & FG", "Frame Generator", "LARP_FRAME_GENERATOR",
                "Selects which generator creates interpolated frames: NVIDIA DLSS-G (RTX 40/50), AMD FSR (any GPU), MVFG (layer-native, any GPU), or DittoSR.",
                new string[] { "default", "dlss", "fsr", "mvfg", "ditto" },
                new string[] { "Default (F10 menu)", "NVIDIA DLSS-G", "AMD FSR", "MVFG (Any GPU)", "DittoSR" },
                "default", ""
            ),
            new OptionDef(
                "fg_backend", "Upscaling & FG", "DLSS FG Backend", "LARP_FG_BACKEND",
                "Controls how NVIDIA DLSS Frame Generation hooks D3D12. Default leaves selection to larp (NGX by default); Streamline is opt-in when sl.interposer.dll is installed. Ignored on AMD/Intel.",
                new string[] { "default", "streamline", "ngx" },
                new string[] { "Default (Runtime / NGX)", "Streamline (Opt-in)", "NGX (Direct)" },
                "default", "NVIDIA"
            ),
            new OptionDef(
                "reflex", "Upscaling & FG", "NVIDIA Reflex", "LARP_REFLEX",
                "Reduces input latency on NVIDIA GPUs and provides frame pacing markers for Streamline DLSS-G. Boost holds GPU clocks high. Ignored on AMD/Intel.",
                new string[] { "default", "on", "boost", "off" },
                new string[] { "Default (F10 menu)", "On", "On + Boost", "Off" },
                "default", "NVIDIA"
            ),
            new OptionDef(
                "mfg_unlocker", "Upscaling & FG", "Multi-Frame Gen Unlocker", "LARP_MFG_UNLOCKER",
                "Enables Larp's built-in Multi-Frame Generation unlocker (2x-6x on RTX 40/50 with DLSS-G 310.1+) or external unlocker DLL.",
                new string[] { "0", "1" },
                new string[] { "Off", "On" },
                "0", "NVIDIA"
            ),

            // Stability & Perf
            new OptionDef(
                "texture_detail", "Stability & Perf", "Texture Detail", "LARP_TEXTURE_DETAIL",
                "Drops streamed texture resolution by 1 or 2 mip levels to cut VRAM usage on 6-8 GB GPUs. Full leaves native textures untouched.",
                new string[] { "default", "full", "1 level down", "2 levels down" },
                new string[] { "Default (F10 menu)", "Full", "1 Level Down (Save VRAM)", "2 Levels Down (Low VRAM)" },
                "default", ""
            ),
            new OptionDef(
                "stream_budget", "Stability & Perf", "Stream Budget (MB)", "--stream-budget",
                "Caps the title's streamed texture and geometry pool (Series X default 6236 MB, Series S 3977 MB). Lower to 3000-4000 MB on 8-10 GB cards to prevent VRAM spills.",
                new string[] { "default", "2000", "3000", "4000", "5000", "6000" },
                new string[] { "Default (Console limit)", "2000 MB", "3000 MB", "4000 MB", "5000 MB", "6000 MB" },
                "default", ""
            ),
            new OptionDef(
                "kept_mips_mb", "Stability & Perf", "Unused Mip Cache Cap", "LARP_KEPT_MIPS_MB",
                "Caps VRAM used for retaining unloaded mip levels so VRAM does not climb over long sessions. Auto picks 1/24 of card budget (128-512 MB).",
                new string[] { "auto", "128", "256", "384", "512", "0" },
                new string[] { "Auto (128-512 MB)", "128 MB", "256 MB", "384 MB", "512 MB", "Disabled (0 MB)" },
                "auto", ""
            ),
            new OptionDef(
                "pipeline_wait_ms", "Stability & Perf", "Pipeline Hitch Cap", "LARP_PIPELINE_WAIT_MS",
                "Opt-in per-frame wait budget (ms) for newly encountered non-lasting graphics pipelines. Off (Default) uses larp's standard wait path; 8 ms softens shader-compile hitches while driving.",
                new string[] { "0", "8", "4", "16" },
                new string[] { "Off (Default)", "8 ms (Opt-in)", "4 ms (Strict)", "16 ms" },
                "0", ""
            ),
            new OptionDef(
                "keep_drawn", "Stability & Perf", "Keep Drawn Pipelines", "LARP_KEEP_DRAWN_PIPELINES",
                "Keeps graphics pipelines drawn in earlier runs resident in RAM at startup (larp default: On; auto-pauses below 4 GB commit headroom).",
                new string[] { "1", "0" },
                new string[] { "On (Default)", "Off" },
                "1", ""
            ),
            new OptionDef(
                "keep_world_load", "Stability & Perf", "Keep World-Load Pipelines", "LARP_KEEP_WORLD_LOAD",
                "Opt-in: keeps up to 256 graphics pipelines created during world load resident in RAM (auto-pauses below 4 GB commit). Only recommended for 24 GB+ RAM PCs.",
                new string[] { "0", "1" },
                new string[] { "Off (Default)", "On (24 GB+ RAM)" },
                "0", ""
            ),
            new OptionDef(
                "cpu_fast_caches", "Stability & Perf", "CPU Draw Caches (Experimental)", "LARP_TEXTURE_AT_CACHE",
                "Opt-in experimental caches (LARP_TEXTURE_AT_CACHE and LARP_COPY_MEMO) tested on Linux Proton RTX 5090; not yet validated on native Windows D3D12, AMD, or Intel. Leave Off unless testing.",
                new string[] { "0", "1" },
                new string[] { "Off (Default)", "On (Experimental)" },
                "0", ""
            ),
            new OptionDef(
                "preload_threads", "Stability & Perf", "Shader Compile Threads", "LARP_PRELOAD_THREADS",
                "Worker thread count for background shader/pipeline compilation (~0.5 GB RAM per worker). Use Low on 16 GB RAM PCs to avoid paging.",
                new string[] { "auto", "low", "medium", "high", "max" },
                new string[] { "Auto (Default)", "Low (25% cores)", "Medium (50% cores)", "High (75% cores)", "Max (All cores)" },
                "auto", ""
            ),
            new OptionDef(
                "skip_intro", "Stability & Perf", "Skip Intro Movie", "-skipToIIS",
                "Opt-in: passes -skipToIIS and LARP_SKIP_INTRO=1 to skip the startup intro video straight to the menu.",
                new string[] { "0", "1" },
                new string[] { "Off (Default)", "Skip Intro" },
                "0", ""
            ),
            new OptionDef(
                "perf_overlay", "Stability & Perf", "Performance Overlay", "LARP_PERF_OVERLAY",
                "Shows the built-in FPS / frame-time / VRAM overlay at startup. Default leaves it to F10; press F9 anytime in-game to toggle.",
                new string[] { "off", "mini", "medium" },
                new string[] { "Off (Toggle with F9)", "Mini Overlay", "Medium Overlay" },
                "off", ""
            ),
            new OptionDef(
                "trainer", "Stability & Perf", "Trainer Shared Page", "LARP_TRAINER",
                "Opt-in: maps the Z-ROX shared controller-hold memory page for external trainers (larp default: Off).",
                new string[] { "0", "1" },
                new string[] { "Off (Default)", "Enabled" },
                "0", ""
            )
        };

        public static readonly OptionDef[] ControlOptions = new OptionDef[]
        {
            new OptionDef(
                "controls", "Input Mode & Prompts", "Input Mode", "LARP_CONTROLS",
                "Auto uses keyboard & mouse until a gamepad is touched. Gamepad Only keeps the mouse cursor free; Mouse & Keyboard disables gamepad takeover.",
                new string[] { "auto", "pad", "mnk" },
                new string[] { "Auto (Pad + KBM)", "Gamepad Only", "Mouse & Keyboard" },
                "auto", ""
            ),
            new OptionDef(
                "prompts", "Input Mode & Prompts", "On-Screen Button Icons", "LARP_PROMPTS",
                "Chooses button icons shown in the HUD. Auto picks PlayStation symbols when a DualSense/DS4 is connected, PC keys in KBM mode, or Xbox otherwise.",
                new string[] { "auto", "playstation", "xbox", "keys" },
                new string[] { "Auto Detect", "PlayStation (Cross/Circle)", "Xbox (A/B/X/Y)", "PC Keyboard Keys" },
                "auto", ""
            ),
            new OptionDef(
                "ds_triggers", "DualSense Native HID", "Adaptive Triggers (L2/R2)", "LARP_DS_TRIGGERS",
                "Enables Larp's native USB/Bluetooth HID PS5 adaptive triggers, vehicle R2 throttle notch, dynamic lightbar, and PS5 rumble curve. No DS4Windows required.",
                new string[] { "auto", "1", "0" },
                new string[] { "Auto (When PS Pad Found)", "Force On", "Off" },
                "auto", "DualSense"
            ),
            new OptionDef(
                "ds_trigger_strength", "DualSense Native HID", "Trigger Resistance", "LARP_DS_TRIGGER_STRENGTH",
                "Scales DualSense adaptive trigger motor resistance. Default leaves control to F10 -> Controls (Strong by default).",
                new string[] { "default", "strong", "medium", "weak", "off" },
                new string[] { "Default (F10 / Strong)", "Strong", "Medium", "Weak", "Off" },
                "default", "DualSense"
            ),
            new OptionDef(
                "ds_haptics", "DualSense Native HID", "DualSense Audio Haptics", "LARP_DS_HAPTICS",
                "Routes the title's PadHaptics submix directly to USB DualSense voice-coil actuators (channels 3-4) via WASAPI.",
                new string[] { "auto", "1", "0" },
                new string[] { "Auto (USB DualSense)", "On", "Off" },
                "auto", "DualSense"
            ),
            new OptionDef(
                "ds_touchpad", "DualSense Native HID", "Capacitive Touchpad", "LARP_DS_TOUCHPAD",
                "Native DualSense/DS4 touchpad: world-map 1-finger pan, 2-finger pinch-zoom, and 4-direction gameplay swipes. Split maps right-click to Menu.",
                new string[] { "auto", "map", "split", "0" },
                new string[] { "Auto (Map + Swipes)", "Map Pan & Pinch Only", "Split Click (View / Menu)", "Off (Click Only)" },
                "auto", "DualSense"
            ),
            new OptionDef(
                "ds_lightbar", "DualSense Native HID", "Controller Lightbar LED", "LARP_DS_LIGHTBAR",
                "Dynamic follows live PS5 lightbar effects (character colors, police flashes). Pick a static color or Off to override.",
                new string[] { "dynamic", "blue", "red", "amber", "magenta", "white", "off" },
                new string[] { "Dynamic (Game Controlled)", "Blue", "Red", "Amber", "Magenta", "White", "Off" },
                "dynamic", "DualSense"
            ),
            new OptionDef(
                "mouse_camera", "Mouse & Keyboard", "Mouse Camera Mode", "LARP_MOUSE_CAMERA",
                "Default uses larp's direct 1:1 mouse camera when MnK is active without pinning the env var. Choose Stick to restore emulated right-stick movement.",
                new string[] { "default", "direct", "stick" },
                new string[] { "Default (Direct 1:1)", "Direct 1:1 Mouse", "Emulated Stick" },
                "default", ""
            ),
            new OptionDef(
                "keyboard_driving", "Mouse & Keyboard", "Keyboard Driving (WASD)", "LARP_KEYBOARD_DRIVING",
                "Maps W/S to gas/brake, A/D to steer, Space to handbrake, and Shift/Ctrl to lean while driving with a keyboard.",
                new string[] { "auto", "1", "0" },
                new string[] { "Auto (By controls.ini)", "On", "Off" },
                "auto", ""
            ),
            new OptionDef(
                "vehicle_auto_center", "Mouse & Keyboard", "Vehicle Camera Auto-Center", "LARP_VEHICLE_AUTO_CENTER",
                "Controls whether the vehicle camera re-centers behind the car after mouse movement. Auto holds free camera for 1.5 s before smoothly centering.",
                new string[] { "auto", "1", "0" },
                new string[] { "Auto (1.5s Delay)", "Always Auto-Center", "Free Camera (Off)" },
                "auto", ""
            ),
            new OptionDef(
                "map_mouse", "Mouse & Keyboard", "World Map Mouse Controls", "LARP_MAP_MOUSE",
                "Default uses larp's built-in world map mouse support (pan, click waypoint, scroll zoom) without pinning the env var.",
                new string[] { "default", "1", "wheel", "0" },
                new string[] { "Default (Full Mouse)", "Full Mouse (Pan/Click/Wheel)", "Scroll Wheel Zoom Only", "Off" },
                "default", ""
            ),
            new OptionDef(
                "first_person", "Mouse & Keyboard", "Start in First-Person", "LARP_FIRST_PERSON",
                "Starts with the title's first-person camera enabled. Can be toggled live anytime with F7.",
                new string[] { "0", "1" },
                new string[] { "Off (Toggle with F7)", "On" },
                "0", ""
            )
        };

        public LauncherConfig(string rootDir)
        {
            this.rootDir = rootDir;
            this.iniPath = Path.Combine(rootDir, "launcher.ini");
            this.gameDirFile = Path.Combine(rootDir, "game-dir.txt");
            LoadDefaults();
            LoadFiles();
        }

        public bool HadExistingIni { get { return hadExistingIni; } }

        void LoadDefaults()
        {
            foreach (OptionDef o in GraphicsOptions) values[o.Key] = o.DefaultValue;
            foreach (OptionDef o in ControlOptions) values[o.Key] = o.DefaultValue;
            values["active_profile"] = "custom";
            values["streamline_dir"] = "";
            values["game_dir"] = "";
        }

        void LoadFiles()
        {
            if (!File.Exists(iniPath))
            {
                string optIni = Path.Combine(rootDir, "options.ini");
                if (File.Exists(optIni))
                {
                    try
                    {
                        foreach (string raw in File.ReadAllLines(optIni, Encoding.UTF8))
                        {
                            string line = StripComment(raw);
                            int eq = line.IndexOf('=');
                            if (eq <= 0) continue;
                            string k = line.Substring(0, eq).Trim().ToLowerInvariant();
                            string v = line.Substring(eq + 1).Trim().ToLowerInvariant();
                            if (k == "frame_rate" && v.Length > 0) values["frame_rate"] = v;
                            if (k == "stream_budget" && v.Length > 0) values["stream_budget"] = v;
                        }
                    }
                    catch (Exception) { }
                }
            }

            if (File.Exists(iniPath))
            {
                hadExistingIni = true;
                try
                {
                    foreach (string raw in File.ReadAllLines(iniPath, Encoding.UTF8))
                    {
                        string t = raw.Trim();
                        if (t.Length == 0 || t.StartsWith(";") || t.StartsWith("#")) continue;
                        int eq = t.IndexOf('=');
                        if (eq <= 0) continue;
                        string k = t.Substring(0, eq).Trim();
                        string v = t.Substring(eq + 1).Trim();
                        values[k] = v;
                    }
                }
                catch (Exception) { }
            }

            if (File.Exists(gameDirFile))
            {
                try
                {
                    string[] lines = File.ReadAllLines(gameDirFile, Encoding.UTF8);
                    if (lines.Length > 0)
                    {
                        string gd = lines[0].Trim().Trim('"');
                        if (gd.Length > 0) values["game_dir"] = gd;
                    }
                }
                catch (Exception) { }
            }
        }

        static string StripComment(string line)
        {
            int idx = line.IndexOfAny(new char[] { ';', '#' });
            return (idx >= 0 ? line.Substring(0, idx) : line).Trim();
        }

        public string Get(string key, string fallback)
        {
            string v;
            return values.TryGetValue(key, out v) ? v : fallback;
        }

        public void Set(string key, string value)
        {
            values[key] = value ?? "";
        }

        public string GameDir
        {
            get { return Get("game_dir", "").Trim().Trim('"'); }
            set
            {
                string clean = (value ?? "").Trim().Trim('"').TrimEnd('\\');
                values["game_dir"] = clean;
                try
                {
                    if (clean.Length > 0)
                        File.WriteAllText(gameDirFile, clean + Environment.NewLine, new UTF8Encoding(false));
                }
                catch (Exception) { }
            }
        }

        public string GameExePath
        {
            get
            {
                string gd = GameDir;
                if (gd.Length == 0) return "";
                return Path.Combine(gd, "game_scarlett_master.exe");
            }
        }

        public bool HasValidGameDir
        {
            get
            {
                string exe = GameExePath;
                return exe.Length > 0 && File.Exists(exe);
            }
        }

        public void Save()
        {
            try
            {
                List<string> keys = new List<string>(values.Keys);
                keys.Sort(StringComparer.OrdinalIgnoreCase);
                List<string> lines = new List<string>();
                lines.Add("; Larp Launcher settings (UTF-8, saved automatically)");
                foreach (string k in keys)
                {
                    lines.Add(k + " = " + (values[k] ?? "").Replace("\r", "").Replace("\n", " "));
                }
                File.WriteAllLines(iniPath, lines.ToArray(), new UTF8Encoding(false));
            }
            catch (Exception) { }
        }

        // Short hardware-specific description shown inside each ProfileTile on Home.
        public static string DescribeProfile(string profileId, HardwareSnapshot hw, PackageStatus pkg)
        {
            if (profileId == "recommended")
            {
                string tier = hw.GpuVramGb >= 11.0 ? "Series X" : "Series S";
                string res = hw.RecommendedResolution(false);
                if (res == "default") res = "Native";
                if (hw.IsNvidia)
                {
                    string dlss = hw.IsNvidiaTuringOrAmpere ? "DLSS E" : "F10 defaults";
                    return string.Format("{0}, {1}, {2}", tier, res, dlss);
                }
                if (hw.IsAmd)
                    return string.Format("{0}, {1}, FSR / F10 defaults", tier, res);
                return string.Format("{0}, {1}, F10 defaults", tier, res);
            }
            if (profileId == "performance")
            {
                string tier = hw.GpuVramGb >= 12.0 ? "Series X" : "Series S";
                string res = hw.GpuVramGb >= 11.0 ? hw.RecommendedResolution(false) : "1080p";
                return string.Format("{0}, {1}, Performance scale", tier, res);
            }
            if (profileId == "quality")
            {
                string tier = hw.GpuVramGb >= 10.0 ? "Series X" : "Series S";
                string up = hw.IsNvidia ? "DLSS Quality (K)" : hw.IsAmd ? "FSR Quality" : "Quality scale";
                return string.Format("{0}, {1}, Sharpen Off", tier, up);
            }
            return "Series S, 1080p, 60 FPS, 3 GB pool & safe defaults";
        }

        public string ApplyProfile(string profileId, HardwareSnapshot hw, PackageStatus pkg)
        {
            Set("active_profile", profileId);
            Set("display_mode", "default");
            Set("no_tearing", "0");
            Set("hdr", "0");
            Set("skip_intro", "0");
            Set("keep_drawn", "1");
            Set("keep_world_load", "0");
            Set("pipeline_wait_ms", "0");
            Set("cpu_fast_caches", "0");
            Set("trainer", "0");
            Set("perf_overlay", "off");
            Set("mfg_unlocker", "0");

            if (profileId == "safe")
            {
                Set("console", "series-s");
                Set("resolution", "1920x1080");
                Set("frame_rate", "60");
                Set("upscaler", "default");
                Set("upscaler_scale", "balanced");
                Set("sharpening", "default");
                Set("dlss_preset", hw.IsNvidia ? "E" : "default");
                Set("frame_generation", "off");
                Set("frame_generator", "default");
                Set("fg_backend", "default");
                Set("reflex", "default");
                Set("texture_detail", hw.GpuVramGb > 0.5 && hw.GpuVramGb < 8.5 ? "1 level down" : "default");
                Set("stream_budget", "3000");
                Set("kept_mips_mb", "128");
                Set("preload_threads", "low");
                Save();
                return "Safe Compatibility (Series S, 1080p, 60 FPS, 3 GB stream budget)";
            }

            bool highVram = hw.GpuVramGb >= 11.0;
            bool lowRam = hw.RamGb > 0.5 && hw.RamGb < 18.0;
            bool isPerf = profileId == "performance";
            bool isQuality = profileId == "quality";

            // Console & VRAM pools (only override when hardware needs a tighter budget)
            bool useSeriesX = isPerf ? (hw.GpuVramGb >= 12.0) : isQuality ? (hw.GpuVramGb >= 10.0) : highVram;
            Set("console", useSeriesX ? "series-x" : "series-s");
            if (useSeriesX)
            {
                Set("stream_budget", "default");
                Set("texture_detail", isQuality ? "full" : "default");
                Set("kept_mips_mb", "auto");
            }
            else
            {
                Set("stream_budget", hw.GpuVramGb >= 9.0 ? "4000" : "3000");
                Set("texture_detail", (!isQuality && hw.GpuVramGb > 0.5 && hw.GpuVramGb < 8.5) ? "1 level down" : "default");
                Set("kept_mips_mb", "256");
            }

            Set("resolution", profileId == "recommended" ? "default" : hw.RecommendedResolution(isPerf && !highVram));
            Set("sharpening", isQuality ? "off" : "default");
            Set("preload_threads", lowRam ? "low" : "auto");
            Set("frame_generation", "default");
            Set("frame_generator", "default");
            Set("fg_backend", "default");
            Set("reflex", "default");
            Set("frame_rate", "default");

            // Keep Recommended minimal so F10 settings stay editable and warm-manifest stays shared.
            if (hw.IsNvidia)
            {
                Set("upscaler", (profileId == "recommended" || !pkg.HasDlss) ? "default" : "dlss");
                Set("upscaler_scale", isPerf ? "performance" : isQuality ? "quality" : "default");
                Set("dlss_preset", hw.IsNvidiaTuringOrAmpere ? "E" : (isQuality ? "K" : "default"));
            }
            else if (hw.IsAmd)
            {
                Set("upscaler", (profileId == "recommended" || !pkg.HasFsr) ? "default" : "fsr");
                Set("upscaler_scale", isPerf ? "performance" : isQuality ? "quality" : "default");
                Set("dlss_preset", "default");
            }
            else
            {
                Set("upscaler", "default");
                Set("upscaler_scale", isPerf ? "performance" : isQuality ? "quality" : "default");
                Set("dlss_preset", "default");
            }

            if (profileId == "recommended")
            {
                ApplyDetectedInput(hw);
            }

            Save();
            return DescribeProfile(profileId, hw, pkg);
        }

        public void ApplyDetectedInput(HardwareSnapshot hw)
        {
            // Keep Auto unless user explicitly picks a controller override; larp auto-detects DualSense/Xbox/KBM.
            ApplyInputQuickMode("auto");
        }

        public void ApplyInputQuickMode(string mode)
        {
            if (mode == "ps")
            {
                Set("controls", "pad");
                Set("prompts", "playstation");
                Set("ds_triggers", "1");
                Set("ds_haptics", "auto");
                Set("ds_touchpad", "auto");
            }
            else if (mode == "xbox")
            {
                Set("controls", "pad");
                Set("prompts", "xbox");
                Set("ds_triggers", "auto");
            }
            else if (mode == "kbm")
            {
                Set("controls", "mnk");
                Set("prompts", "keys");
                Set("mouse_camera", "default");
                Set("keyboard_driving", "1");
                Set("vehicle_auto_center", "0");
                Set("ds_triggers", "auto");
            }
            else
            {
                Set("controls", "auto");
                Set("prompts", "auto");
                Set("ds_triggers", "auto");
                Set("keyboard_driving", "auto");
                Set("vehicle_auto_center", "auto");
            }
            Save();
        }

        public int CurrentInputQuickIndex()
        {
            string c = Get("controls", "auto");
            string p = Get("prompts", "auto");
            if (c == "mnk" || p == "keys") return 3;
            if (p == "xbox" || (c == "pad" && p != "playstation")) return 2;
            if (p == "playstation" || Get("ds_triggers", "auto") == "1") return 1;
            return 0;
        }

        public ProcessStartInfo BuildRunStartInfo(HardwareSnapshot hw, PackageStatus pkg, bool preloadOnly)
        {
            Directory.CreateDirectory(pkg.CacheDir);
            Directory.CreateDirectory(pkg.DataDir);
            Directory.CreateDirectory(pkg.LogsDir);

            List<string> args = new List<string>();
            args.Add("run");
            args.Add(QuoteArg(GameExePath));
            args.Add("--execute");

            string console = Get("console", "series-x");
            args.Add("--console");
            args.Add(string.Equals(console, "series-s", StringComparison.OrdinalIgnoreCase) ? "series-s" : "series-x");

            string budget = Get("stream_budget", "default");
            if (!string.Equals(budget, "default", StringComparison.OrdinalIgnoreCase) && budget.Length > 0)
            {
                args.Add("--stream-budget");
                args.Add(budget);
            }

            if (!preloadOnly && Get("skip_intro", "0") == "1")
            {
                args.Add("--");
                args.Add("-skipToIIS");
            }

            ProcessStartInfo psi = new ProcessStartInfo();
            psi.FileName = pkg.LarpExe;
            psi.Arguments = string.Join(" ", args.ToArray());
            psi.WorkingDirectory = pkg.RootDir;
            psi.UseShellExecute = false;
            psi.CreateNoWindow = true;
            psi.RedirectStandardOutput = true;
            psi.RedirectStandardError = true;

            // Clear stale inherited LARP_* variables just like the bundled launchers.
            List<string> stale = new List<string>();
            foreach (object keyObj in psi.EnvironmentVariables.Keys)
            {
                string key = Convert.ToString(keyObj);
                if (key.StartsWith("LARP_", StringComparison.OrdinalIgnoreCase))
                    stale.Add(key);
            }
            foreach (string key in stale)
                psi.EnvironmentVariables.Remove(key);

            // Core runtime paths (matching docs/launchers/*.bat).
            psi.EnvironmentVariables["LARP_CACHE_DIR"] = pkg.CacheDir;
            psi.EnvironmentVariables["LARP_DATA_DIR"] = pkg.DataDir;
            if (GameDir.Length > 0)
                psi.EnvironmentVariables["LARP_GAME_DIR"] = GameDir;
            if (Directory.Exists(Path.Combine(pkg.BinDir, "dlss")))
                psi.EnvironmentVariables["LARP_DLSS_PATH"] = Path.Combine(pkg.BinDir, "dlss");
            if (Directory.Exists(Path.Combine(pkg.BinDir, "fsr")))
                psi.EnvironmentVariables["LARP_FSR_PATH"] = Path.Combine(pkg.BinDir, "fsr");
            if (pkg.HasShaderReplace)
                psi.EnvironmentVariables["LARP_SHADER_REPLACE"] = Path.Combine(pkg.BinDir, "shader-replace");

            // Export ONLY explicit non-default overrides so F10 (settings.ini) stays editable
            // and warm-manifest-v1.bin keeps the same environment identity as the batch launchers.

            // Display
            SetIfNotDefault(psi, "LARP_RESOLUTION", Get("resolution", "default"));
            SetIfNotDefault(psi, "LARP_DISPLAY_MODE", Get("display_mode", "default"));
            SetIfNotDefault(psi, "LARP_FRAME_RATE", Get("frame_rate", "default"));
            if (Get("no_tearing", "0") == "1") psi.EnvironmentVariables["LARP_NO_TEARING"] = "1";
            if (Get("hdr", "0") == "1") psi.EnvironmentVariables["LARP_HDR"] = "1";
            if (Get("skip_intro", "0") == "1") psi.EnvironmentVariables["LARP_SKIP_INTRO"] = "1";

            // Upscaling & Frame Generation
            SetIfNotDefault(psi, "LARP_UPSCALER", Get("upscaler", "default"));
            SetIfNotDefault(psi, "LARP_UPSCALER_SCALE", Get("upscaler_scale", "default"));
            SetIfNotDefault(psi, "LARP_SHARPENING", Get("sharpening", "default"));
            SetIfNotDefault(psi, "LARP_FRAME_GENERATION", Get("frame_generation", "default"));
            SetIfNotDefault(psi, "LARP_FRAME_GENERATOR", Get("frame_generator", "default"));

            if (hw.IsNvidia)
            {
                SetIfNotDefault(psi, "LARP_DLSS_PRESET", Get("dlss_preset", "default"));
                SetIfNotDefault(psi, "LARP_REFLEX", Get("reflex", "default"));
                if (Get("mfg_unlocker", "0") == "1") psi.EnvironmentVariables["LARP_MFG_UNLOCKER"] = "1";

                string fgBackend = Get("fg_backend", "default");
                if (string.Equals(fgBackend, "streamline", StringComparison.OrdinalIgnoreCase) && pkg.HasStreamline)
                {
                    psi.EnvironmentVariables["LARP_FG_BACKEND"] = "streamline";
                    psi.EnvironmentVariables["LARP_STREAMLINE_DIR"] = pkg.StreamlineDir;
                }
                else if (string.Equals(fgBackend, "ngx", StringComparison.OrdinalIgnoreCase))
                {
                    psi.EnvironmentVariables["LARP_FG_BACKEND"] = "ngx";
                }
            }

            // Stability & Performance (all experimental / non-default switches are opt-in)
            SetIfNotDefault(psi, "LARP_TEXTURE_DETAIL", Get("texture_detail", "default"));
            SetIfNotAuto(psi, "LARP_PRELOAD_THREADS", Get("preload_threads", "auto"));
            SetIfNotAuto(psi, "LARP_KEPT_MIPS_MB", Get("kept_mips_mb", "auto"));
            if (Get("keep_drawn", "1") == "0") psi.EnvironmentVariables["LARP_KEEP_DRAWN_PIPELINES"] = "0";
            if (Get("keep_world_load", "0") == "1") psi.EnvironmentVariables["LARP_KEEP_WORLD_LOAD"] = "1";
            string waitMs = Get("pipeline_wait_ms", "0");
            if (!string.IsNullOrEmpty(waitMs) && waitMs != "0")
                psi.EnvironmentVariables["LARP_PIPELINE_WAIT_MS"] = waitMs;
            if (Get("cpu_fast_caches", "0") == "1")
            {
                psi.EnvironmentVariables["LARP_TEXTURE_AT_CACHE"] = "1";
                psi.EnvironmentVariables["LARP_COPY_MEMO"] = "1";
            }
            string overlay = Get("perf_overlay", "off");
            if (!string.IsNullOrEmpty(overlay) && !string.Equals(overlay, "off", StringComparison.OrdinalIgnoreCase))
                psi.EnvironmentVariables["LARP_PERF_OVERLAY"] = overlay;
            if (Get("trainer", "0") == "1") psi.EnvironmentVariables["LARP_TRAINER"] = "1";

            // Controls & DualSense (only export non-default overrides)
            SetIfNotAuto(psi, "LARP_CONTROLS", Get("controls", "auto"));
            SetIfNotAuto(psi, "LARP_PROMPTS", Get("prompts", "auto"));
            SetIfNotAuto(psi, "LARP_DS_TRIGGERS", Get("ds_triggers", "auto"));
            SetIfNotDefault(psi, "LARP_DS_TRIGGER_STRENGTH", Get("ds_trigger_strength", "default"));
            SetIfNotAuto(psi, "LARP_DS_HAPTICS", Get("ds_haptics", "auto"));
            SetIfNotAuto(psi, "LARP_DS_TOUCHPAD", Get("ds_touchpad", "auto"));
            string lightbar = Get("ds_lightbar", "dynamic");
            if (!string.IsNullOrEmpty(lightbar) && !string.Equals(lightbar, "dynamic", StringComparison.OrdinalIgnoreCase))
                psi.EnvironmentVariables["LARP_DS_LIGHTBAR"] = lightbar;
            SetIfNotDefault(psi, "LARP_MOUSE_CAMERA", Get("mouse_camera", "default"));
            SetIfNotAuto(psi, "LARP_KEYBOARD_DRIVING", Get("keyboard_driving", "auto"));
            SetIfNotAuto(psi, "LARP_VEHICLE_AUTO_CENTER", Get("vehicle_auto_center", "auto"));
            SetIfNotDefault(psi, "LARP_MAP_MOUSE", Get("map_mouse", "default"));
            if (Get("first_person", "0") == "1") psi.EnvironmentVariables["LARP_FIRST_PERSON"] = "1";

            if (preloadOnly)
                psi.EnvironmentVariables["LARP_PRELOAD"] = "1";

            return psi;
        }

        // Headless CI self-test invoked via `LarpLauncher.exe --self-test`.
        public static int RunSelfTest()
        {
            string tempRoot = Path.Combine(Path.GetTempPath(), "larp-launcher-selftest-" + Guid.NewGuid().ToString("N"));
            try
            {
                Directory.CreateDirectory(tempRoot);
                PackageStatus pkg = PackageStatus.Inspect(tempRoot, "");

                HardwareSnapshot nv5070 = new HardwareSnapshot();
                nv5070.GpuName = "NVIDIA GeForce RTX 5070";
                nv5070.GpuVendorId = 0x10DE;
                nv5070.GpuVramGb = 12.0;
                nv5070.RamGb = 32.0;
                nv5070.ScreenWidth = 2560;
                nv5070.ScreenHeight = 1440;

                HardwareSnapshot amd7800 = new HardwareSnapshot();
                amd7800.GpuName = "AMD Radeon RX 7800 XT";
                amd7800.GpuVendorId = 0x1002;
                amd7800.GpuVramGb = 16.0;
                amd7800.RamGb = 32.0;

                HardwareSnapshot intelArc = new HardwareSnapshot();
                intelArc.GpuName = "Intel Arc A770";
                intelArc.GpuVendorId = 0x8086;
                intelArc.GpuVramGb = 16.0;
                intelArc.RamGb = 16.0;

                // 1. Default config must NOT export experimental switches or default-valued LARP_* vars.
                LauncherConfig cfg = new LauncherConfig(tempRoot);
                ProcessStartInfo defPsi = cfg.BuildRunStartInfo(nv5070, pkg, false);
                string[] mustBeAbsent = new string[]
                {
                    "LARP_TEXTURE_AT_CACHE", "LARP_COPY_MEMO", "LARP_TRAINER", "LARP_PIPELINE_WAIT_MS",
                    "LARP_DISPLAY_MODE", "LARP_FRAME_RATE", "LARP_SHARPENING", "LARP_FG_BACKEND",
                    "LARP_CONTROLS", "LARP_PROMPTS", "LARP_DS_TRIGGER_STRENGTH", "LARP_DS_TOUCHPAD",
                    "LARP_MOUSE_CAMERA", "LARP_MAP_MOUSE", "LARP_KEEP_DRAWN_PIPELINES", "LARP_SKIP_INTRO"
                };
                foreach (string k in mustBeAbsent)
                {
                    if (defPsi.EnvironmentVariables.ContainsKey(k))
                        throw new InvalidOperationException("Default config unexpectedly exported " + k);
                }

                // 2. No profile may auto-enable experimental switches, and AMD/Intel must never emit NVIDIA vars.
                string[] profiles = new string[] { "recommended", "performance", "quality", "safe" };
                HardwareSnapshot[] rigs = new HardwareSnapshot[] { nv5070, amd7800, intelArc };
                string[] nvidiaOnly = new string[] { "LARP_DLSS_PRESET", "LARP_REFLEX", "LARP_FG_BACKEND", "LARP_MFG_UNLOCKER" };
                foreach (HardwareSnapshot rig in rigs)
                {
                    foreach (string prof in profiles)
                    {
                        LauncherConfig pcfg = new LauncherConfig(tempRoot);
                        pcfg.ApplyProfile(prof, rig, pkg);
                        ProcessStartInfo psi = pcfg.BuildRunStartInfo(rig, pkg, false);
                        if (psi.EnvironmentVariables.ContainsKey("LARP_TEXTURE_AT_CACHE")
                            || psi.EnvironmentVariables.ContainsKey("LARP_COPY_MEMO")
                            || psi.EnvironmentVariables.ContainsKey("LARP_TRAINER")
                            || psi.EnvironmentVariables.ContainsKey("LARP_PIPELINE_WAIT_MS"))
                        {
                            throw new InvalidOperationException("Profile '" + prof + "' enabled an experimental/opt-in switch.");
                        }
                        if (!rig.IsNvidia)
                        {
                            foreach (string nvKey in nvidiaOnly)
                            {
                                if (psi.EnvironmentVariables.ContainsKey(nvKey))
                                    throw new InvalidOperationException("Non-NVIDIA rig emitted " + nvKey + " in profile " + prof);
                            }
                        }
                    }
                }

                // 3. Explicit user overrides ARE exported properly.
                LauncherConfig ov = new LauncherConfig(tempRoot);
                ov.Set("display_mode", "windowed");
                ov.Set("controls", "mnk");
                ov.Set("prompts", "keys");
                ov.Set("keep_drawn", "0");
                ov.Set("pipeline_wait_ms", "8");
                ov.Set("cpu_fast_caches", "1");
                ov.Set("trainer", "1");
                ProcessStartInfo ovPsi = ov.BuildRunStartInfo(nv5070, pkg, false);
                if (ovPsi.EnvironmentVariables["LARP_DISPLAY_MODE"] != "windowed"
                    || ovPsi.EnvironmentVariables["LARP_CONTROLS"] != "mnk"
                    || ovPsi.EnvironmentVariables["LARP_PROMPTS"] != "keys"
                    || ovPsi.EnvironmentVariables["LARP_KEEP_DRAWN_PIPELINES"] != "0"
                    || ovPsi.EnvironmentVariables["LARP_PIPELINE_WAIT_MS"] != "8"
                    || ovPsi.EnvironmentVariables["LARP_TEXTURE_AT_CACHE"] != "1"
                    || ovPsi.EnvironmentVariables["LARP_COPY_MEMO"] != "1"
                    || ovPsi.EnvironmentVariables["LARP_TRAINER"] != "1")
                {
                    throw new InvalidOperationException("Explicit user overrides were not exported as expected.");
                }

                // 4. Short-timeout command capture kills a slow child, waits for exit,
                //    drains partial output, and marks TimedOut / !Succeeded.
                string selfExe = Assembly.GetExecutingAssembly().Location;
                CommandCaptureResult timedOutRes = CommandRunner.Run(
                    selfExe, "--self-test-child 5000 0 before-timeout", tempRoot, 1000);
                if (!timedOutRes.Started || !timedOutRes.TimedOut || timedOutRes.Succeeded)
                    throw new InvalidOperationException("Short-timeout self-test did not report timeout cleanly.");
                if (timedOutRes.CombinedOutput.IndexOf("before-timeout", StringComparison.Ordinal) < 0)
                    throw new InvalidOperationException("Short-timeout self-test failed to drain stdout before kill.");
                if (timedOutRes.CombinedOutput.IndexOf("child-finished", StringComparison.Ordinal) >= 0)
                    throw new InvalidOperationException("Short-timeout child unexpectedly completed instead of timing out.");

                // 5. Long zip-logs-style capture uses the no-short-timeout policy and completes cleanly
                //    even when runtime exceeds the short timeout threshold used above.
                CommandCaptureResult longZipRes = CommandRunner.Run(
                    selfExe, "--self-test-child 1500 0 zip-logs-archive", tempRoot, CommandRunner.ZipLogsTimeoutMs);
                if (!longZipRes.Started || longZipRes.TimedOut || !longZipRes.Succeeded || longZipRes.ExitCode != 0)
                    throw new InvalidOperationException("Long zip-logs-style self-test failed: " + longZipRes.DescribeFailure());
                if (longZipRes.CombinedOutput.IndexOf("zip-logs-archive", StringComparison.Ordinal) < 0
                    || longZipRes.CombinedOutput.IndexOf("child-finished", StringComparison.Ordinal) < 0)
                    throw new InvalidOperationException("Long zip-logs-style self-test did not capture full output.");

                // 6. Non-zero exit code is never treated as success.
                CommandCaptureResult failRes = CommandRunner.Run(
                    selfExe, "--self-test-child 0 7 zip-write-error", tempRoot, CommandRunner.ZipLogsTimeoutMs);
                if (!failRes.Started || failRes.TimedOut || failRes.Succeeded || failRes.ExitCode != 7)
                    throw new InvalidOperationException("Non-zero exit self-test did not preserve failure exit code.");
                if (failRes.CombinedOutput.IndexOf("zip-write-error", StringComparison.Ordinal) < 0)
                    throw new InvalidOperationException("Non-zero exit self-test did not capture error output.");

                return 0;
            }
            catch (Exception ex)
            {
                Console.Error.WriteLine("LarpLauncher self-test failed: " + ex.Message);
                return 1;
            }
            finally
            {
                try { if (Directory.Exists(tempRoot)) Directory.Delete(tempRoot, true); }
                catch (Exception) { }
            }
        }

        static void SetIfNotDefault(ProcessStartInfo psi, string envName, string val)
        {
            if (!string.IsNullOrEmpty(val) && !string.Equals(val, "default", StringComparison.OrdinalIgnoreCase))
                psi.EnvironmentVariables[envName] = val;
        }

        static void SetIfNotAuto(ProcessStartInfo psi, string envName, string val)
        {
            if (!string.IsNullOrEmpty(val) && !string.Equals(val, "auto", StringComparison.OrdinalIgnoreCase))
                psi.EnvironmentVariables[envName] = val;
        }

        static string QuoteArg(string arg)
        {
            if (string.IsNullOrEmpty(arg)) return "\"\"";
            if (arg.IndexOf(' ') < 0 && arg.IndexOf('\t') < 0 && arg.IndexOf('"') < 0) return arg;
            return "\"" + arg.Replace("\"", "\\\"") + "\"";
        }
    }

    sealed class CommandCaptureResult
    {
        public bool Started;
        public bool TimedOut;
        public int ExitCode;
        public string StdOut = "";
        public string StdErr = "";
        public string CombinedOutput = "";
        public string ErrorMessage = "";

        public bool Succeeded
        {
            get { return Started && !TimedOut && ExitCode == 0 && string.IsNullOrEmpty(ErrorMessage); }
        }

        public string DescribeFailure()
        {
            if (!string.IsNullOrEmpty(ErrorMessage)) return ErrorMessage;
            if (!Started) return "process failed to start";
            if (TimedOut) return "timed out";
            return "exit code " + ExitCode;
        }
    }

    static class CommandRunner
    {
        // Short timeout for fast driver profile probes (`larp.exe nv-profile`).
        public const int NvProfileTimeoutMs = 15000;
        // No short kill timeout for log archiving (`larp.exe zip-logs`), which may take
        // longer on large play.log / capture folders or slow disks (<= 0 waits until exit).
        public const int ZipLogsTimeoutMs = 0;

        public static CommandCaptureResult Run(string exe, string args, string workDir, int timeoutMs)
        {
            CommandCaptureResult res = new CommandCaptureResult();
            res.ExitCode = -1;
            try
            {
                ProcessStartInfo psi = new ProcessStartInfo(exe, args);
                psi.WorkingDirectory = workDir;
                psi.UseShellExecute = false;
                psi.CreateNoWindow = true;
                psi.RedirectStandardOutput = true;
                psi.RedirectStandardError = true;

                StringBuilder outBuf = new StringBuilder();
                StringBuilder errBuf = new StringBuilder();
                using (Process p = new Process())
                {
                    p.StartInfo = psi;
                    p.OutputDataReceived += delegate (object s, DataReceivedEventArgs e)
                    {
                        if (e.Data != null) { lock (outBuf) { outBuf.AppendLine(e.Data); } }
                    };
                    p.ErrorDataReceived += delegate (object s, DataReceivedEventArgs e)
                    {
                        if (e.Data != null) { lock (errBuf) { errBuf.AppendLine(e.Data); } }
                    };

                    if (!p.Start())
                    {
                        res.ErrorMessage = "Failed to start process.";
                        return res;
                    }
                    res.Started = true;
                    p.BeginOutputReadLine();
                    p.BeginErrorReadLine();

                    if (timeoutMs <= 0)
                    {
                        p.WaitForExit();
                    }
                    else if (!p.WaitForExit(timeoutMs))
                    {
                        res.TimedOut = true;
                        try { p.Kill(); } catch (Exception) { }
                        // Wait for child termination and let async stdout/stderr callbacks drain to EOF.
                        try { p.WaitForExit(); } catch (Exception) { }
                    }
                    else
                    {
                        // Parameterless WaitForExit() flushes async stdout/stderr readers to EOF.
                        p.WaitForExit();
                    }

                    try { res.ExitCode = p.HasExited ? p.ExitCode : -1; }
                    catch (Exception) { res.ExitCode = -1; }

                    lock (outBuf) { res.StdOut = outBuf.ToString().Trim(); }
                    lock (errBuf) { res.StdErr = errBuf.ToString().Trim(); }

                    if (res.StdOut.Length > 0 && res.StdErr.Length > 0)
                        res.CombinedOutput = res.StdOut + "\n" + res.StdErr;
                    else if (res.StdOut.Length > 0)
                        res.CombinedOutput = res.StdOut;
                    else
                        res.CombinedOutput = res.StdErr;

                    return res;
                }
            }
            catch (Exception ex)
            {
                res.ErrorMessage = ex.Message;
                return res;
            }
        }
    }
}
