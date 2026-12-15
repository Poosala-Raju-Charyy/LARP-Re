// Main window and entry point for Larp Launcher.
// C# 5 compatible (.NET Framework 4.0 csc.exe). GPL-3.0-or-later.
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Drawing;
using System.IO;
using System.Reflection;
using System.Text;
using System.Threading;
using System.Windows.Forms;

[assembly: AssemblyTitle("Larp Launcher")]
[assembly: AssemblyProduct("Larp")]
[assembly: AssemblyDescription("Native Windows GUI launcher for the Larp Xbox Series compatibility runtime")]
[assembly: AssemblyCopyright("Larp contributors. GPL-3.0-or-later.")]
[assembly: AssemblyVersion("1.1.0.0")]
[assembly: AssemblyFileVersion("1.1.0.0")]

namespace LarpLauncher
{
    static class Program
    {
        [STAThread]
        static int Main(string[] args)
        {
            if (args != null && args.Length > 0)
            {
                if (string.Equals(args[0], "--self-test-child", StringComparison.OrdinalIgnoreCase))
                    return RunSelfTestChild(args);
                foreach (string a in args)
                {
                    if (string.Equals(a, "--self-test", StringComparison.OrdinalIgnoreCase))
                        return LauncherConfig.RunSelfTest();
                }
            }
            Native.SetProcessDPIAware();
            Application.EnableVisualStyles();
            Application.SetCompatibleTextRenderingDefault(false);
            Application.Run(new LauncherForm());
            return 0;
        }

        static int RunSelfTestChild(string[] args)
        {
            int delayMs = 0;
            int exitCode = 0;
            string message = "";
            if (args.Length > 1) int.TryParse(args[1], out delayMs);
            if (args.Length > 2) int.TryParse(args[2], out exitCode);
            if (args.Length > 3) message = args[3];
            if (!string.IsNullOrEmpty(message))
            {
                Console.Out.WriteLine(message);
                Console.Out.Flush();
            }
            if (delayMs > 0)
                Thread.Sleep(delayMs);
            Console.Out.WriteLine("child-finished");
            Console.Out.Flush();
            return exitCode;
        }
    }

    class LauncherForm : Form
    {
        readonly string rootDir;
        readonly LauncherConfig config;
        HardwareSnapshot hw;
        PackageStatus pkg;

        // Navigation & chrome
        Panel railPanel;
        Panel headerPanel;
        Panel pageHost;
        Panel footerPanel;
        Label pageTitleLabel;
        Label pageSubLabel;
        Label railGpuLabel;
        Label railMemLabel;
        MeterBar railCommitBar;
        readonly Dictionary<string, NavButton> navButtons = new Dictionary<string, NavButton>();
        readonly Dictionary<string, Panel> pages = new Dictionary<string, Panel>();
        readonly Dictionary<string, string[]> pageHeaders = new Dictionary<string, string[]>();
        string activePage = "home";
        int zipLogsRunning;

        // Home page controls
        Panel homeScroll;
        CardPanel setupBannerCard;
        Label setupBannerText;
        ActionButton setupBannerBtn;
        bool setupBannerShown;
        CardPanel heroCard;
        CardPanel profilesCard;
        CardPanel summaryCard;
        Panel homeBottomSpacer;
        Label heroBuildLabel;
        Label heroGpuLabel;
        Label heroMemLabel;
        Label heroPadLabel;
        SegmentBar inputQuickBar;
        bool suppressInputBar;
        readonly List<ProfileTile> profileTiles = new List<ProfileTile>();
        Label[] summaryValues;
        ActionButton logToggleBtn;
        CardPanel logDrawerCard;
        TextBox liveLogBox;
        bool logDrawerOpen;

        // Graphics & Controls pages
        readonly List<SettingRow> allSettingRows = new List<SettingRow>();
        readonly List<SettingRow> gfxRows = new List<SettingRow>();
        readonly List<Control> gfxListItems = new List<Control>();
        Panel gfxScrollHost;
        TextBox gfxSearchBox;
        SegmentBar gfxCatBar;
        Label gfxEmptyLabel;
        Label gfxInspectTitle;
        Label gfxInspectValue;
        Label gfxInspectEnv;
        Label gfxInspectDesc;
        Label ctlInspectTitle;
        Label ctlInspectValue;
        Label ctlInspectEnv;
        Label ctlInspectDesc;
        Label ctlLivePadLabel;

        // System & Cache page
        Label gamePathLabel;
        Label gameStateLabel;
        Label streamlinePathLabel;
        Label libsSummaryLabel;
        Label cacheSizeLabel;
        Label dataSizeLabel;
        CardPanel nvProfileCard;
        Label nvProfileStatusLabel;
        ActionButton nvProfileApplyBtn;
        ActionButton clearCacheBtn;

        // Footer controls
        Panel statusDot;
        Label footerStatusLabel;
        ActionButton preloadBtn;
        ActionButton playBtn;

        // Running child process state
        Process runningProc;
        StreamWriter logWriter;
        readonly object logLock = new object();
        readonly Queue<string> pendingLines = new Queue<string>();
        System.Windows.Forms.Timer uiPollTimer;
        string currentLogPath = "";
        bool isPreloadRun;

        public LauncherForm()
        {
            rootDir = ResolveRootDir();
            config = new LauncherConfig(rootDir);
            hw = HardwareSnapshot.Detect();
            pkg = PackageStatus.Inspect(rootDir, config.Get("streamline_dir", ""));

            // First-run smart setup for any PC (NVIDIA, AMD, Intel, 6-24 GB VRAM, 16-64 GB RAM).
            if (!config.HadExistingIni)
            {
                if (!config.HasValidGameDir)
                {
                    string autoFound = PackageStatus.TryFindGameDir(rootDir);
                    if (autoFound.Length > 0) config.GameDir = autoFound;
                }
                config.ApplyProfile("recommended", hw, pkg);
            }

            Text = "Larp Launcher";
            StartPosition = FormStartPosition.CenterScreen;
            BackColor = Theme.Back;
            ForeColor = Theme.Text;
            Font = Theme.Body;
            ClientSize = new Size(Scaling.Px(1080), Scaling.Px(750));
            MinimumSize = new Size(Scaling.Px(940), Scaling.Px(640));
            DoubleBuffered = true;

            BuildChrome();
            BuildHomePage();
            BuildGraphicsPage();
            BuildControlsPage();
            BuildSystemPage();

            SelectPage("home");
            RefreshAllState();

            uiPollTimer = new System.Windows.Forms.Timer();
            uiPollTimer.Interval = 200;
            uiPollTimer.Tick += OnPollTick;
            uiPollTimer.Start();

            HandleCreated += delegate { Native.ApplyDarkTitleBar(Handle); };
            Shown += delegate { LayoutHomeStack(); StartBackgroundProbes(); };
            FormClosing += OnLauncherClosing;
        }

        protected override bool ProcessCmdKey(ref Message msg, Keys keyData)
        {
            if (keyData == (Keys.Control | Keys.D1)) { SelectPage("home"); return true; }
            if (keyData == (Keys.Control | Keys.D2)) { SelectPage("graphics"); return true; }
            if (keyData == (Keys.Control | Keys.D3)) { SelectPage("controls"); return true; }
            if (keyData == (Keys.Control | Keys.D4)) { SelectPage("system"); return true; }
            return base.ProcessCmdKey(ref msg, keyData);
        }

        static string ResolveRootDir()
        {
            string exeDir = AppDomain.CurrentDomain.BaseDirectory.TrimEnd('\\', '/');
            if (File.Exists(Path.Combine(Path.Combine(exeDir, "bin"), "larp.exe"))) return exeDir;
            if (File.Exists(Path.Combine(exeDir, "larp.exe")))
            {
                DirectoryInfo parent = Directory.GetParent(exeDir);
                if (parent != null && string.Equals(Path.GetFileName(exeDir), "bin", StringComparison.OrdinalIgnoreCase))
                    return parent.FullName;
                return exeDir;
            }
            return exeDir;
        }

        void BuildChrome()
        {
            int railW = Scaling.Px(236);
            int footerH = Scaling.Px(66);
            int headerH = Scaling.Px(72);

            // Footer docked bottom
            footerPanel = new Panel();
            footerPanel.Size = new Size(ClientSize.Width, footerH);
            footerPanel.Dock = DockStyle.Bottom;
            footerPanel.BackColor = Theme.Panel;
            footerPanel.Paint += delegate (object s, PaintEventArgs e)
            {
                using (Pen p = new Pen(Theme.Border, 1f))
                    e.Graphics.DrawLine(p, 0, 0, footerPanel.Width, 0);
            };
            Controls.Add(footerPanel);

            statusDot = new Panel();
            statusDot.Size = new Size(Scaling.Px(9), Scaling.Px(9));
            statusDot.Location = new Point(Scaling.Px(20), (footerH - statusDot.Height) / 2);
            statusDot.BackColor = Theme.Good;
            footerPanel.Controls.Add(statusDot);

            footerStatusLabel = new Label();
            footerStatusLabel.UseMnemonic = false;
            footerStatusLabel.Location = new Point(Scaling.Px(38), Scaling.Px(12));
            footerStatusLabel.Size = new Size(Scaling.Px(660), Scaling.Px(42));
            footerStatusLabel.Anchor = AnchorStyles.Left | AnchorStyles.Right | AnchorStyles.Top;
            footerStatusLabel.ForeColor = Theme.Dim;
            footerStatusLabel.Font = Theme.Body;
            footerStatusLabel.TextAlign = ContentAlignment.MiddleLeft;
            footerPanel.Controls.Add(footerStatusLabel);

            playBtn = new ActionButton();
            playBtn.Text = "Play";
            playBtn.Kind = ButtonKind.Primary;
            playBtn.Size = new Size(Scaling.Px(148), Scaling.Px(42));
            playBtn.Location = new Point(footerPanel.Width - playBtn.Width - Scaling.Px(20), (footerH - playBtn.Height) / 2);
            playBtn.Anchor = AnchorStyles.Right | AnchorStyles.Top;
            playBtn.Click += OnPlayClicked;
            footerPanel.Controls.Add(playBtn);

            preloadBtn = new ActionButton();
            preloadBtn.Text = "Preload Shaders";
            preloadBtn.Kind = ButtonKind.Secondary;
            preloadBtn.Size = new Size(Scaling.Px(134), Scaling.Px(42));
            preloadBtn.Location = new Point(playBtn.Left - preloadBtn.Width - Scaling.Px(10), (footerH - preloadBtn.Height) / 2);
            preloadBtn.Anchor = AnchorStyles.Right | AnchorStyles.Top;
            preloadBtn.Click += OnPreloadClicked;
            footerPanel.Controls.Add(preloadBtn);

            // Left navigation rail
            railPanel = new Panel();
            railPanel.Size = new Size(railW, ClientSize.Height - footerH);
            railPanel.Dock = DockStyle.Left;
            railPanel.BackColor = Theme.Rail;
            railPanel.Paint += delegate (object s, PaintEventArgs e)
            {
                using (Pen p = new Pen(Theme.Border, 1f))
                    e.Graphics.DrawLine(p, railPanel.Width - 1, 0, railPanel.Width - 1, railPanel.Height);
            };
            Controls.Add(railPanel);

            Label brand = new Label();
            brand.Text = "LARP";
            brand.Font = Theme.Brand;
            brand.ForeColor = Theme.Text;
            brand.Location = new Point(Scaling.Px(18), Scaling.Px(18));
            brand.Size = new Size(railW - Scaling.Px(36), Scaling.Px(30));
            railPanel.Controls.Add(brand);

            Label subBrand = new Label();
            subBrand.Text = "Compatibility Runtime";
            subBrand.Font = Theme.Small;
            subBrand.ForeColor = Theme.Muted;
            subBrand.Location = new Point(Scaling.Px(19), Scaling.Px(48));
            subBrand.Size = new Size(railW - Scaling.Px(36), Scaling.Px(18));
            railPanel.Controls.Add(subBrand);

            int navY = Scaling.Px(88);
            AddNavItem("home", NavIcon.Play, "Home", "Home", "Quick profiles, detected hardware, and launch controls.", ref navY);
            AddNavItem("graphics", NavIcon.Sliders, "Graphics & Perf", "Graphics & Perf", "Display, upscaling, frame generation, and hitch controls.", ref navY);
            AddNavItem("controls", NavIcon.Gamepad, "Input & DualSense", "Input & DualSense", "Controller mode, button prompts, DualSense HID, and KBM.", ref navY);
            AddNavItem("system", NavIcon.Tools, "System", "System & Cache", "Game directory, cache tools, shader heap, and bug reports.", ref navY);

            // Bottom hardware readout inside rail (real DXGI + memory metrics)
            CardPanel railHwCard = new CardPanel();
            railHwCard.BackColor = Theme.Panel;
            railHwCard.Size = new Size(railW - Scaling.Px(24), Scaling.Px(104));
            railHwCard.Location = new Point(Scaling.Px(12), railPanel.Height - railHwCard.Height - Scaling.Px(14));
            railHwCard.Anchor = AnchorStyles.Left | AnchorStyles.Bottom;
            railPanel.Controls.Add(railHwCard);

            Label hwKicker = new Label();
            hwKicker.Text = "THIS PC";
            hwKicker.Font = Theme.Kicker;
            hwKicker.ForeColor = Theme.Muted;
            hwKicker.Location = new Point(Scaling.Px(12), Scaling.Px(9));
            hwKicker.Size = new Size(railHwCard.Width - Scaling.Px(24), Scaling.Px(15));
            railHwCard.Controls.Add(hwKicker);

            railGpuLabel = new Label();
            railGpuLabel.UseMnemonic = false;
            railGpuLabel.Text = hw.GpuSummary;
            railGpuLabel.Font = Theme.SmallBold;
            railGpuLabel.ForeColor = Theme.Text;
            railGpuLabel.Location = new Point(Scaling.Px(12), Scaling.Px(26));
            railGpuLabel.Size = new Size(railHwCard.Width - Scaling.Px(24), Scaling.Px(32));
            railHwCard.Controls.Add(railGpuLabel);

            railMemLabel = new Label();
            railMemLabel.UseMnemonic = false;
            railMemLabel.Font = Theme.Small;
            railMemLabel.ForeColor = Theme.Dim;
            railMemLabel.Location = new Point(Scaling.Px(12), Scaling.Px(62));
            railMemLabel.Size = new Size(railHwCard.Width - Scaling.Px(24), Scaling.Px(18));
            railHwCard.Controls.Add(railMemLabel);

            railCommitBar = new MeterBar();
            railCommitBar.Location = new Point(Scaling.Px(12), Scaling.Px(84));
            railCommitBar.Size = new Size(railHwCard.Width - Scaling.Px(24), Scaling.Px(6));
            railHwCard.Controls.Add(railCommitBar);

            // Main content column
            Panel mainArea = new Panel();
            mainArea.Size = new Size(ClientSize.Width - railW, ClientSize.Height - footerH);
            mainArea.Dock = DockStyle.Fill;
            mainArea.BackColor = Theme.Back;
            Controls.Add(mainArea);
            mainArea.BringToFront();

            headerPanel = new Panel();
            headerPanel.Size = new Size(mainArea.Width, headerH);
            headerPanel.Dock = DockStyle.Top;
            headerPanel.BackColor = Theme.Back;
            headerPanel.Paint += delegate (object s, PaintEventArgs e)
            {
                using (Pen p = new Pen(Theme.Border, 1f))
                    e.Graphics.DrawLine(p, Scaling.Px(28), headerPanel.Height - 1, headerPanel.Width - Scaling.Px(28), headerPanel.Height - 1);
            };
            mainArea.Controls.Add(headerPanel);

            pageTitleLabel = new Label();
            pageTitleLabel.UseMnemonic = false;
            pageTitleLabel.Font = Theme.PageTitle;
            pageTitleLabel.ForeColor = Theme.Text;
            pageTitleLabel.Location = new Point(Scaling.Px(28), Scaling.Px(13));
            pageTitleLabel.Size = new Size(Scaling.Px(680), Scaling.Px(28));
            headerPanel.Controls.Add(pageTitleLabel);

            pageSubLabel = new Label();
            pageSubLabel.UseMnemonic = false;
            pageSubLabel.Font = Theme.Body;
            pageSubLabel.ForeColor = Theme.Dim;
            pageSubLabel.Location = new Point(Scaling.Px(29), Scaling.Px(43));
            pageSubLabel.Size = new Size(Scaling.Px(740), Scaling.Px(20));
            headerPanel.Controls.Add(pageSubLabel);

            pageHost = new Panel();
            pageHost.Size = new Size(mainArea.Width, mainArea.Height - headerH);
            pageHost.Dock = DockStyle.Fill;
            pageHost.BackColor = Theme.Back;
            mainArea.Controls.Add(pageHost);
            pageHost.BringToFront();
        }

        void AddNavItem(string key, NavIcon icon, string navLabel, string pageTitle, string subtitle, ref int y)
        {
            NavButton btn = new NavButton();
            btn.Icon = icon;
            btn.Text = navLabel;
            btn.Location = new Point(Scaling.Px(12), y);
            btn.Size = new Size(railPanel.Width - Scaling.Px(24), Scaling.Px(40));
            btn.Click += delegate { SelectPage(key); };
            railPanel.Controls.Add(btn);
            navButtons[key] = btn;
            pageHeaders[key] = new string[] { pageTitle, subtitle };
            y += Scaling.Px(46);
        }

        void SelectPage(string key)
        {
            activePage = key;
            foreach (KeyValuePair<string, NavButton> kv in navButtons)
                kv.Value.Selected = (kv.Key == key);
            foreach (KeyValuePair<string, Panel> kv in pages)
                kv.Value.Visible = (kv.Key == key);
            string[] hdr;
            if (pageHeaders.TryGetValue(key, out hdr))
            {
                pageTitleLabel.Text = hdr[0];
                pageSubLabel.Text = hdr[1];
            }
        }

        void BuildHomePage()
        {
            homeScroll = new Panel();
            homeScroll.Size = new Size(Scaling.Px(856), Scaling.Px(612));
            homeScroll.Dock = DockStyle.Fill;
            homeScroll.AutoScroll = true;
            homeScroll.BackColor = Theme.Back;
            homeScroll.HandleCreated += delegate { Native.ApplyDarkScrollBar(homeScroll.Handle); };
            pageHost.Controls.Add(homeScroll);
            pages["home"] = homeScroll;

            int padX = Scaling.Px(28);
            int contentW = Scaling.Px(792);

            // Conditional setup/warning banner (hidden once game dir & commit are healthy)
            setupBannerCard = new CardPanel();
            setupBannerCard.BackColor = Color.FromArgb(40, 32, 24);
            setupBannerCard.BorderColor = Theme.Warn;
            setupBannerCard.Location = new Point(padX, Scaling.Px(16));
            setupBannerCard.Size = new Size(contentW, Scaling.Px(54));
            homeScroll.Controls.Add(setupBannerCard);

            setupBannerText = new Label();
            setupBannerText.UseMnemonic = false;
            setupBannerText.Font = Theme.BodyBold;
            setupBannerText.ForeColor = Theme.Warn;
            setupBannerText.Location = new Point(Scaling.Px(16), Scaling.Px(8));
            setupBannerText.Size = new Size(contentW - Scaling.Px(190), Scaling.Px(38));
            setupBannerText.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right;
            setupBannerText.TextAlign = ContentAlignment.MiddleLeft;
            setupBannerCard.Controls.Add(setupBannerText);

            setupBannerBtn = new ActionButton();
            setupBannerBtn.Text = "Select Game Folder";
            setupBannerBtn.Kind = ButtonKind.Primary;
            setupBannerBtn.Size = new Size(Scaling.Px(156), Scaling.Px(32));
            setupBannerBtn.Location = new Point(contentW - Scaling.Px(170), Scaling.Px(11));
            setupBannerBtn.Anchor = AnchorStyles.Top | AnchorStyles.Right;
            setupBannerBtn.Click += delegate { BrowseGameDir(); };
            setupBannerCard.Controls.Add(setupBannerBtn);

            // 1. Hardware & Input Strip
            heroCard = new CardPanel();
            heroCard.Name = "heroCard";
            heroCard.Size = new Size(contentW, Scaling.Px(124));
            homeScroll.Controls.Add(heroCard);

            heroBuildLabel = new Label();
            heroBuildLabel.UseMnemonic = false;
            heroBuildLabel.Font = Theme.SectionTitle;
            heroBuildLabel.ForeColor = Theme.Text;
            heroBuildLabel.Location = new Point(Scaling.Px(18), Scaling.Px(12));
            heroBuildLabel.Size = new Size(contentW - Scaling.Px(36), Scaling.Px(22));
            heroBuildLabel.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right;
            heroCard.Controls.Add(heroBuildLabel);

            heroGpuLabel = new Label();
            heroGpuLabel.UseMnemonic = false;
            heroGpuLabel.Font = Theme.Body;
            heroGpuLabel.ForeColor = Theme.Dim;
            heroGpuLabel.Location = new Point(Scaling.Px(18), Scaling.Px(36));
            heroGpuLabel.Size = new Size(contentW - Scaling.Px(36), Scaling.Px(20));
            heroGpuLabel.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right;
            heroCard.Controls.Add(heroGpuLabel);

            heroMemLabel = new Label();
            heroMemLabel.UseMnemonic = false;
            heroMemLabel.Font = Theme.Small;
            heroMemLabel.ForeColor = Theme.Muted;
            heroMemLabel.Location = new Point(Scaling.Px(18), Scaling.Px(58));
            heroMemLabel.Size = new Size(contentW - Scaling.Px(36), Scaling.Px(18));
            heroMemLabel.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right;
            heroCard.Controls.Add(heroMemLabel);

            heroPadLabel = new Label();
            heroPadLabel.UseMnemonic = false;
            heroPadLabel.Font = Theme.Small;
            heroPadLabel.ForeColor = Theme.Dim;
            heroPadLabel.Location = new Point(Scaling.Px(18), Scaling.Px(88));
            heroPadLabel.Size = new Size(Scaling.Px(310), Scaling.Px(22));
            heroPadLabel.TextAlign = ContentAlignment.MiddleLeft;
            heroCard.Controls.Add(heroPadLabel);

            inputQuickBar = new SegmentBar();
            inputQuickBar.Items = new string[] { "Auto Input", "DualSense / PS", "Xbox Pad", "Mouse & KB" };
            inputQuickBar.Location = new Point(contentW - Scaling.Px(438), Scaling.Px(82));
            inputQuickBar.Size = new Size(Scaling.Px(420), Scaling.Px(30));
            inputQuickBar.Anchor = AnchorStyles.Top | AnchorStyles.Right;
            inputQuickBar.SelectedIndexChanged += delegate
            {
                if (suppressInputBar) return;
                string[] modes = new string[] { "auto", "ps", "xbox", "kbm" };
                config.ApplyInputQuickMode(modes[inputQuickBar.SelectedIndex]);
                SyncSettingRowsFromConfig();
                RefreshAllState();
                AppendLog("[launcher] Input quick-mode switched to: " + inputQuickBar.Items[inputQuickBar.SelectedIndex]);
            };
            heroCard.Controls.Add(inputQuickBar);

            // 2. One-Click Hardware Profiles
            profilesCard = new CardPanel();
            profilesCard.Name = "profilesCard";
            profilesCard.Size = new Size(contentW, Scaling.Px(132));
            homeScroll.Controls.Add(profilesCard);

            Label profKicker = new Label();
            profKicker.UseMnemonic = false;
            profKicker.Text = "QUICK PROFILES (TUNED FOR YOUR HARDWARE)";
            profKicker.Font = Theme.Kicker;
            profKicker.ForeColor = Theme.Muted;
            profKicker.Location = new Point(Scaling.Px(18), Scaling.Px(12));
            profKicker.Size = new Size(Scaling.Px(420), Scaling.Px(16));
            profilesCard.Controls.Add(profKicker);

            string[,] defs = new string[,]
            {
                { "recommended", "Auto-Tuned" },
                { "performance", "Max FPS" },
                { "quality", "Visual Clarity" },
                { "safe", "Safe Mode" }
            };
            for (int i = 0; i < 4; i++)
            {
                string id = defs[i, 0];
                string title = defs[i, 1];
                ProfileTile tile = new ProfileTile(id, title, LauncherConfig.DescribeProfile(id, hw, pkg));
                tile.Click += delegate
                {
                    string summary = config.ApplyProfile(id, hw, pkg);
                    SyncSettingRowsFromConfig();
                    RefreshAllState();
                    AppendLog("[launcher] Applied profile '" + title + "': " + summary);
                };
                profilesCard.Controls.Add(tile);
                profileTiles.Add(tile);
            }
            profilesCard.Resize += delegate { LayoutProfileTiles(profilesCard); };
            LayoutProfileTiles(profilesCard);

            // 3. Active Launch Summary + Quick Tools
            summaryCard = new CardPanel();
            summaryCard.Name = "summaryCard";
            summaryCard.Size = new Size(contentW, Scaling.Px(190));
            homeScroll.Controls.Add(summaryCard);

            Label sumKicker = new Label();
            sumKicker.Text = "ACTIVE LAUNCH CONFIGURATION";
            sumKicker.Font = Theme.Kicker;
            sumKicker.ForeColor = Theme.Muted;
            sumKicker.Location = new Point(Scaling.Px(18), Scaling.Px(12));
            sumKicker.Size = new Size(Scaling.Px(320), Scaling.Px(16));
            summaryCard.Controls.Add(sumKicker);

            string[] sumKeys = new string[]
            {
                "Console & Memory", "Display & Cap",
                "Upscaling & Frame Gen", "Stutter & Perf",
                "Controls & Prompts", "Game Directory"
            };
            summaryValues = new Label[6];
            for (int i = 0; i < 6; i++)
            {
                int col = i % 2;
                int row = i / 2;
                int x = col == 0 ? Scaling.Px(18) : Scaling.Px(404);
                int sy = Scaling.Px(34) + row * Scaling.Px(34);

                Label k = new Label();
                k.UseMnemonic = false;
                k.Text = sumKeys[i];
                k.Font = Theme.Small;
                k.ForeColor = Theme.Muted;
                k.Location = new Point(x, sy);
                k.Size = new Size(Scaling.Px(360), Scaling.Px(14));
                summaryCard.Controls.Add(k);

                Label v = new Label();
                v.UseMnemonic = false;
                v.Font = Theme.BodyBold;
                v.ForeColor = Theme.Text;
                v.Location = new Point(x, sy + Scaling.Px(15));
                v.Size = new Size(Scaling.Px(366), Scaling.Px(18));
                v.AutoEllipsis = true;
                summaryCard.Controls.Add(v);
                summaryValues[i] = v;
            }

            int btnY = Scaling.Px(146);
            int bx = Scaling.Px(18);
            ActionButton editCtlBtn = new ActionButton();
            editCtlBtn.Text = "Edit controls.ini";
            editCtlBtn.Size = new Size(Scaling.Px(134), Scaling.Px(30));
            editCtlBtn.Location = new Point(bx, btnY);
            editCtlBtn.Click += delegate { OpenControlsIni(); };
            summaryCard.Controls.Add(editCtlBtn);
            bx += editCtlBtn.Width + Scaling.Px(10);

            ActionButton editSetBtn = new ActionButton();
            editSetBtn.Text = "Edit settings.ini";
            editSetBtn.Size = new Size(Scaling.Px(134), Scaling.Px(30));
            editSetBtn.Location = new Point(bx, btnY);
            editSetBtn.Click += delegate { OpenSettingsIni(); };
            summaryCard.Controls.Add(editSetBtn);
            bx += editSetBtn.Width + Scaling.Px(10);

            ActionButton openLogBtn = new ActionButton();
            openLogBtn.Text = "Open Play Log";
            openLogBtn.Size = new Size(Scaling.Px(124), Scaling.Px(30));
            openLogBtn.Location = new Point(bx, btnY);
            openLogBtn.Click += delegate { OpenLatestLog(); };
            summaryCard.Controls.Add(openLogBtn);

            logToggleBtn = new ActionButton();
            logToggleBtn.Text = "Show Console Log";
            logToggleBtn.Size = new Size(Scaling.Px(144), Scaling.Px(30));
            logToggleBtn.Location = new Point(contentW - Scaling.Px(162), btnY);
            logToggleBtn.Anchor = AnchorStyles.Top | AnchorStyles.Right;
            logToggleBtn.Click += delegate
            {
                SetLogDrawerOpen(!logDrawerOpen);
            };
            summaryCard.Controls.Add(logToggleBtn);

            // 4. Collapsible Live Console Drawer (auto-opens during Play/Preload)
            logDrawerCard = new CardPanel();
            logDrawerCard.Name = "logDrawerCard";
            logDrawerCard.Size = new Size(contentW, Scaling.Px(168));
            logDrawerCard.Visible = false;
            homeScroll.Controls.Add(logDrawerCard);

            Label logKicker = new Label();
            logKicker.Text = "LIVE RUNTIME OUTPUT (F10 MENU | F9 OVERLAY | F7 FIRST-PERSON | ALT+ENTER FULLSCREEN)";
            logKicker.Font = Theme.Kicker;
            logKicker.ForeColor = Theme.Muted;
            logKicker.Location = new Point(Scaling.Px(16), Scaling.Px(10));
            logKicker.Size = new Size(contentW - Scaling.Px(32), Scaling.Px(16));
            logDrawerCard.Controls.Add(logKicker);

            liveLogBox = new TextBox();
            liveLogBox.Multiline = true;
            liveLogBox.ReadOnly = true;
            liveLogBox.ScrollBars = ScrollBars.Vertical;
            liveLogBox.BorderStyle = BorderStyle.None;
            liveLogBox.BackColor = Theme.Back;
            liveLogBox.ForeColor = Theme.Dim;
            liveLogBox.Font = Theme.Mono;
            liveLogBox.Location = new Point(Scaling.Px(16), Scaling.Px(30));
            liveLogBox.Size = new Size(contentW - Scaling.Px(32), Scaling.Px(124));
            liveLogBox.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right | AnchorStyles.Bottom;
            liveLogBox.Text = "Ready. Press Play to launch Larp, or pick a quick profile above." + Environment.NewLine;
            logDrawerCard.Controls.Add(liveLogBox);

            homeBottomSpacer = new Panel();
            homeBottomSpacer.Size = new Size(10, Scaling.Px(18));
            homeScroll.Controls.Add(homeBottomSpacer);

            homeScroll.Resize += delegate { LayoutHomeStack(); };
            LayoutHomeStack();
        }

        void LayoutProfileTiles(CardPanel card)
        {
            if (profileTiles.Count == 0 || card == null) return;
            int pad = Scaling.Px(18);
            int gap = Scaling.Px(10);
            int avail = Math.Max(Scaling.Px(400), card.ClientSize.Width - pad * 2 - gap * (profileTiles.Count - 1));
            int tileW = avail / profileTiles.Count;
            int y = Scaling.Px(34);
            int h = Scaling.Px(84);
            for (int i = 0; i < profileTiles.Count; i++)
            {
                profileTiles[i].Location = new Point(pad + i * (tileW + gap), y);
                profileTiles[i].Size = new Size(tileW, h);
            }
        }

        void LayoutHomeStack()
        {
            if (homeScroll == null || heroCard == null) return;
            int padX = Scaling.Px(28);
            int gap = Scaling.Px(14);
            int availW = homeScroll.ClientSize.Width - padX * 2;
            int contentW = Math.Max(Scaling.Px(640), availW);
            int y = homeScroll.AutoScrollPosition.Y + Scaling.Px(16);

            homeScroll.SuspendLayout();
            if (setupBannerCard != null)
            {
                setupBannerCard.Visible = setupBannerShown;
                if (setupBannerShown)
                {
                    setupBannerCard.Bounds = new Rectangle(padX, y, contentW, setupBannerCard.Height);
                    y += setupBannerCard.Height + gap;
                }
            }

            CardPanel[] fixedCards = new CardPanel[] { heroCard, profilesCard, summaryCard };
            foreach (CardPanel c in fixedCards)
            {
                if (c == null) continue;
                c.Bounds = new Rectangle(padX, y, contentW, c.Height);
                y += c.Height + gap;
            }
            LayoutProfileTiles(profilesCard);

            if (logDrawerCard != null)
            {
                logDrawerCard.Visible = logDrawerOpen;
                if (logDrawerOpen)
                {
                    logDrawerCard.Bounds = new Rectangle(padX, y, contentW, logDrawerCard.Height);
                    y += logDrawerCard.Height + gap;
                }
            }

            if (homeBottomSpacer != null)
                homeBottomSpacer.Location = new Point(0, y);

            homeScroll.ResumeLayout(true);
        }

        void SetLogDrawerOpen(bool open)
        {
            logDrawerOpen = open;
            if (logDrawerCard != null) logDrawerCard.Visible = open;
            if (logToggleBtn != null) logToggleBtn.Text = open ? "Hide Console Log" : "Show Console Log";
            LayoutHomeStack();
        }

        void BuildGraphicsPage()
        {
            Panel page = new Panel();
            page.Size = new Size(Scaling.Px(856), Scaling.Px(612));
            page.Dock = DockStyle.Fill;
            page.BackColor = Theme.Back;
            page.Visible = false;
            pageHost.Controls.Add(page);
            pages["graphics"] = page;

            // Top search + category filter bar (docked full-width across both list and inspector)
            Panel filterBar = new Panel();
            filterBar.Dock = DockStyle.Top;
            filterBar.Height = Scaling.Px(54);
            filterBar.BackColor = Theme.Back;
            page.Controls.Add(filterBar);

            gfxCatBar = new SegmentBar();
            gfxCatBar.Items = new string[] { "All", "Display", "Upscaling & FG", "Stability & Perf" };
            gfxCatBar.Location = new Point(Scaling.Px(28), Scaling.Px(12));
            gfxCatBar.Size = new Size(Scaling.Px(420), Scaling.Px(30));
            gfxCatBar.SelectedIndexChanged += delegate { ApplyGraphicsFilter(); };
            filterBar.Controls.Add(gfxCatBar);

            CardPanel searchWrap = new CardPanel();
            searchWrap.BackColor = Theme.Panel;
            searchWrap.Location = new Point(Scaling.Px(460), Scaling.Px(12));
            searchWrap.Size = new Size(Scaling.Px(356), Scaling.Px(30));
            searchWrap.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right;
            filterBar.Controls.Add(searchWrap);

            Label searchHint = new Label();
            searchHint.Text = "Filter:";
            searchHint.Font = Theme.Small;
            searchHint.ForeColor = Theme.Muted;
            searchHint.Location = new Point(Scaling.Px(10), Scaling.Px(6));
            searchHint.Size = new Size(Scaling.Px(42), Scaling.Px(18));
            searchWrap.Controls.Add(searchHint);

            gfxSearchBox = new TextBox();
            gfxSearchBox.BorderStyle = BorderStyle.None;
            gfxSearchBox.BackColor = Theme.Panel;
            gfxSearchBox.ForeColor = Theme.Text;
            gfxSearchBox.Font = Theme.Body;
            gfxSearchBox.Location = new Point(Scaling.Px(54), Scaling.Px(6));
            gfxSearchBox.Size = new Size(searchWrap.Width - Scaling.Px(66), Scaling.Px(18));
            gfxSearchBox.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right;
            gfxSearchBox.TextChanged += delegate { ApplyGraphicsFilter(); };
            searchWrap.Controls.Add(gfxSearchBox);

            // Right inspector pane
            int inspectorW = Scaling.Px(276);
            Panel rightPane = new Panel();
            rightPane.Dock = DockStyle.Right;
            rightPane.Width = inspectorW + Scaling.Px(28);
            rightPane.BackColor = Theme.Back;
            page.Controls.Add(rightPane);

            CardPanel inspectCard = BuildInspectorCard(inspectorW, out gfxInspectTitle, out gfxInspectValue, out gfxInspectEnv, out gfxInspectDesc);
            inspectCard.Location = new Point(Scaling.Px(8), Scaling.Px(8));
            rightPane.Controls.Add(inspectCard);

            // Reset to recommended shortcut under inspector
            ActionButton autoBtn = new ActionButton();
            autoBtn.Text = "Reset to Auto-Tuned";
            autoBtn.Size = new Size(inspectorW, Scaling.Px(34));
            autoBtn.Location = new Point(Scaling.Px(8), inspectCard.Bottom + Scaling.Px(12));
            autoBtn.Click += delegate
            {
                string summary = config.ApplyProfile("recommended", hw, pkg);
                SyncSettingRowsFromConfig();
                RefreshAllState();
                AppendLog("[launcher] Reset graphics to Auto-Tuned: " + summary);
            };
            rightPane.Controls.Add(autoBtn);

            // Scrollable options host
            gfxScrollHost = new Panel();
            gfxScrollHost.Dock = DockStyle.Fill;
            gfxScrollHost.AutoScroll = true;
            gfxScrollHost.BackColor = Theme.Back;
            gfxScrollHost.HandleCreated += delegate { Native.ApplyDarkScrollBar(gfxScrollHost.Handle); };
            page.Controls.Add(gfxScrollHost);
            // WinForms docks back-to-front: filterBar outermost Top, then rightPane Right, then gfxScrollHost Fill.
            filterBar.SendToBack();
            gfxScrollHost.BringToFront();

            gfxEmptyLabel = new Label();
            gfxEmptyLabel.UseMnemonic = false;
            gfxEmptyLabel.Text = "No settings match your filter. Clear the search box or switch category.";
            gfxEmptyLabel.Font = Theme.Body;
            gfxEmptyLabel.ForeColor = Theme.Muted;
            gfxEmptyLabel.Location = new Point(Scaling.Px(28), Scaling.Px(24));
            gfxEmptyLabel.Size = new Size(Scaling.Px(460), Scaling.Px(40));
            gfxEmptyLabel.Visible = false;
            gfxScrollHost.Controls.Add(gfxEmptyLabel);

            foreach (OptionDef opt in LauncherConfig.GraphicsOptions)
            {
                SettingRow row = new SettingRow(opt);
                row.SelectedIndex = opt.IndexOf(config.Get(opt.Key, opt.DefaultValue));
                if (opt.VendorTag == "NVIDIA" && !hw.IsNvidia) row.Dimmed = true;

                SettingRow captured = row;
                row.SelectionChanged += delegate
                {
                    config.Set(captured.Option.Key, captured.SelectedValue);
                    config.Set("active_profile", "custom");
                    config.Save();
                    UpdateInspector(captured, gfxRows, gfxInspectTitle, gfxInspectValue, gfxInspectEnv, gfxInspectDesc);
                    RefreshAllState();
                };
                row.Inspected += delegate
                {
                    UpdateInspector(captured, gfxRows, gfxInspectTitle, gfxInspectValue, gfxInspectEnv, gfxInspectDesc);
                };
                gfxRows.Add(row);
                allSettingRows.Add(row);
            }

            gfxScrollHost.Resize += delegate { ResizeGraphicsRows(); };
            ApplyGraphicsFilter();
            if (gfxRows.Count > 0)
                UpdateInspector(gfxRows[0], gfxRows, gfxInspectTitle, gfxInspectValue, gfxInspectEnv, gfxInspectDesc);
        }

        void ApplyGraphicsFilter()
        {
            if (gfxScrollHost == null) return;
            string cat = gfxCatBar.SelectedIndex == 0 ? "" : gfxCatBar.Items[gfxCatBar.SelectedIndex];
            string query = (gfxSearchBox != null ? gfxSearchBox.Text : "").Trim();

            gfxScrollHost.SuspendLayout();
            foreach (Control old in gfxListItems)
                gfxScrollHost.Controls.Remove(old);
            gfxListItems.Clear();

            int padX = Scaling.Px(28);
            int y = Scaling.Px(8);
            int rowW = Math.Max(Scaling.Px(340), gfxScrollHost.ClientSize.Width - Scaling.Px(46));
            string currentCat = null;
            int shownCount = 0;

            foreach (SettingRow row in gfxRows)
            {
                OptionDef opt = row.Option;
                if (cat.Length > 0 && !string.Equals(opt.Category, cat, StringComparison.OrdinalIgnoreCase))
                    continue;
                if (query.Length > 0)
                {
                    bool match = opt.Label.IndexOf(query, StringComparison.OrdinalIgnoreCase) >= 0
                        || opt.EnvName.IndexOf(query, StringComparison.OrdinalIgnoreCase) >= 0
                        || opt.Description.IndexOf(query, StringComparison.OrdinalIgnoreCase) >= 0;
                    if (!match) continue;
                }

                if (!string.Equals(currentCat, opt.Category, StringComparison.Ordinal))
                {
                    if (currentCat != null) y += Scaling.Px(10);
                    currentCat = opt.Category;
                    Label catLbl = new Label();
                    catLbl.UseMnemonic = false;
                    catLbl.Text = currentCat.ToUpperInvariant();
                    catLbl.Font = Theme.Kicker;
                    catLbl.ForeColor = Theme.Accent;
                    catLbl.Location = new Point(padX, y);
                    catLbl.Size = new Size(Scaling.Px(400), Scaling.Px(18));
                    gfxScrollHost.Controls.Add(catLbl);
                    gfxListItems.Add(catLbl);
                    y += Scaling.Px(22);
                }

                row.Location = new Point(padX, y);
                row.Size = new Size(rowW, Scaling.Px(44));
                gfxScrollHost.Controls.Add(row);
                gfxListItems.Add(row);
                y += Scaling.Px(50);
                shownCount++;
            }

            if (shownCount > 0)
            {
                Panel spacer = new Panel();
                spacer.Location = new Point(0, y);
                spacer.Size = new Size(10, Scaling.Px(16));
                gfxScrollHost.Controls.Add(spacer);
                gfxListItems.Add(spacer);
            }
            gfxEmptyLabel.Visible = (shownCount == 0);
            gfxScrollHost.ResumeLayout();
        }

        void ResizeGraphicsRows()
        {
            if (gfxScrollHost == null) return;
            int w = Math.Max(Scaling.Px(340), gfxScrollHost.ClientSize.Width - Scaling.Px(46));
            foreach (SettingRow r in gfxRows) r.Width = w;
        }

        void BuildControlsPage()
        {
            Panel page = new Panel();
            page.Size = new Size(Scaling.Px(856), Scaling.Px(612));
            page.Dock = DockStyle.Fill;
            page.BackColor = Theme.Back;
            page.Visible = false;
            pageHost.Controls.Add(page);
            pages["controls"] = page;

            int inspectorW = Scaling.Px(276);
            Panel rightPane = new Panel();
            rightPane.Dock = DockStyle.Right;
            rightPane.Width = inspectorW + Scaling.Px(28);
            rightPane.BackColor = Theme.Back;
            page.Controls.Add(rightPane);

            CardPanel inspectCard = BuildInspectorCard(inspectorW, out ctlInspectTitle, out ctlInspectValue, out ctlInspectEnv, out ctlInspectDesc);
            inspectCard.Location = new Point(Scaling.Px(8), Scaling.Px(14));
            rightPane.Controls.Add(inspectCard);

            CardPanel quickCard = new CardPanel();
            quickCard.Location = new Point(Scaling.Px(8), inspectCard.Bottom + Scaling.Px(12));
            quickCard.Size = new Size(inspectorW, Scaling.Px(182));
            rightPane.Controls.Add(quickCard);

            Label qk = new Label();
            qk.UseMnemonic = false;
            qk.Text = "DETECTED INPUT & FILES";
            qk.Font = Theme.Kicker;
            qk.ForeColor = Theme.Muted;
            qk.Location = new Point(Scaling.Px(14), Scaling.Px(12));
            qk.Size = new Size(inspectorW - Scaling.Px(28), Scaling.Px(16));
            quickCard.Controls.Add(qk);

            ctlLivePadLabel = new Label();
            ctlLivePadLabel.UseMnemonic = false;
            ctlLivePadLabel.Font = Theme.SmallBold;
            ctlLivePadLabel.ForeColor = Theme.Text;
            ctlLivePadLabel.Location = new Point(Scaling.Px(14), Scaling.Px(32));
            ctlLivePadLabel.Size = new Size(inspectorW - Scaling.Px(28), Scaling.Px(22));
            quickCard.Controls.Add(ctlLivePadLabel);

            ActionButton b1 = new ActionButton();
            b1.Text = "Rescan Controllers";
            b1.Size = new Size(inspectorW - Scaling.Px(28), Scaling.Px(32));
            b1.Location = new Point(Scaling.Px(14), Scaling.Px(60));
            b1.Click += delegate
            {
                hw.RescanControllers();
                RefreshAllState();
                AppendLog("[launcher] Controller scan: " + hw.ControllerSummary);
            };
            quickCard.Controls.Add(b1);

            ActionButton b2 = new ActionButton();
            b2.Text = "Edit controls.ini";
            b2.Size = new Size(inspectorW - Scaling.Px(28), Scaling.Px(32));
            b2.Location = new Point(Scaling.Px(14), Scaling.Px(98));
            b2.Click += delegate { OpenControlsIni(); };
            quickCard.Controls.Add(b2);

            ActionButton b3 = new ActionButton();
            b3.Text = "Edit settings.ini (F10)";
            b3.Size = new Size(inspectorW - Scaling.Px(28), Scaling.Px(32));
            b3.Location = new Point(Scaling.Px(14), Scaling.Px(136));
            b3.Click += delegate { OpenSettingsIni(); };
            quickCard.Controls.Add(b3);

            Panel scrollHost = new Panel();
            scrollHost.Dock = DockStyle.Fill;
            scrollHost.AutoScroll = true;
            scrollHost.BackColor = Theme.Back;
            scrollHost.HandleCreated += delegate { Native.ApplyDarkScrollBar(scrollHost.Handle); };
            page.Controls.Add(scrollHost);
            scrollHost.BringToFront();

            List<SettingRow> pageRows = new List<SettingRow>();
            int padX = Scaling.Px(28);
            int y = Scaling.Px(14);
            string currentCat = null;

            foreach (OptionDef opt in LauncherConfig.ControlOptions)
            {
                if (!string.Equals(currentCat, opt.Category, StringComparison.Ordinal))
                {
                    if (currentCat != null) y += Scaling.Px(10);
                    currentCat = opt.Category;
                    Label catLabel = new Label();
                    catLabel.UseMnemonic = false;
                    catLabel.Text = currentCat.ToUpperInvariant();
                    catLabel.Font = Theme.Kicker;
                    catLabel.ForeColor = Theme.Accent;
                    catLabel.Location = new Point(padX, y);
                    catLabel.Size = new Size(Scaling.Px(460), Scaling.Px(18));
                    scrollHost.Controls.Add(catLabel);
                    y += Scaling.Px(22);
                }

                SettingRow row = new SettingRow(opt);
                row.SelectedIndex = opt.IndexOf(config.Get(opt.Key, opt.DefaultValue));
                row.Location = new Point(padX, y);
                row.Size = new Size(Scaling.Px(490), Scaling.Px(44));

                SettingRow captured = row;
                row.SelectionChanged += delegate
                {
                    config.Set(captured.Option.Key, captured.SelectedValue);
                    config.Save();
                    UpdateInspector(captured, pageRows, ctlInspectTitle, ctlInspectValue, ctlInspectEnv, ctlInspectDesc);
                    RefreshAllState();
                };
                row.Inspected += delegate
                {
                    UpdateInspector(captured, pageRows, ctlInspectTitle, ctlInspectValue, ctlInspectEnv, ctlInspectDesc);
                };

                scrollHost.Controls.Add(row);
                pageRows.Add(row);
                allSettingRows.Add(row);
                y += Scaling.Px(50);
            }

            Panel spacer = new Panel();
            spacer.Location = new Point(0, y);
            spacer.Size = new Size(10, Scaling.Px(16));
            scrollHost.Controls.Add(spacer);

            scrollHost.Resize += delegate
            {
                int w = Math.Max(Scaling.Px(340), scrollHost.ClientSize.Width - Scaling.Px(46));
                foreach (SettingRow r in pageRows) r.Width = w;
            };

            if (pageRows.Count > 0)
                UpdateInspector(pageRows[0], pageRows, ctlInspectTitle, ctlInspectValue, ctlInspectEnv, ctlInspectDesc);
        }

        CardPanel BuildInspectorCard(int width, out Label titleLbl, out Label valLbl, out Label envLbl, out Label descLbl)
        {
            CardPanel card = new CardPanel();
            card.Size = new Size(width, Scaling.Px(320));

            Label kicker = new Label();
            kicker.Text = "OPTION DETAILS";
            kicker.Font = Theme.Kicker;
            kicker.ForeColor = Theme.Muted;
            kicker.Location = new Point(Scaling.Px(14), Scaling.Px(12));
            kicker.Size = new Size(width - Scaling.Px(28), Scaling.Px(16));
            card.Controls.Add(kicker);

            titleLbl = new Label();
            titleLbl.UseMnemonic = false;
            titleLbl.Font = Theme.SectionTitle;
            titleLbl.ForeColor = Theme.Text;
            titleLbl.Location = new Point(Scaling.Px(14), Scaling.Px(34));
            titleLbl.Size = new Size(width - Scaling.Px(28), Scaling.Px(24));
            card.Controls.Add(titleLbl);

            valLbl = new Label();
            valLbl.UseMnemonic = false;
            valLbl.Font = Theme.BodyBold;
            valLbl.ForeColor = Theme.Accent;
            valLbl.Location = new Point(Scaling.Px(14), Scaling.Px(60));
            valLbl.Size = new Size(width - Scaling.Px(28), Scaling.Px(20));
            card.Controls.Add(valLbl);

            envLbl = new Label();
            envLbl.Font = Theme.Mono;
            envLbl.ForeColor = Theme.Muted;
            envLbl.Location = new Point(Scaling.Px(14), Scaling.Px(84));
            envLbl.Size = new Size(width - Scaling.Px(28), Scaling.Px(18));
            card.Controls.Add(envLbl);

            descLbl = new Label();
            descLbl.UseMnemonic = false;
            descLbl.Font = Theme.Body;
            descLbl.ForeColor = Theme.Dim;
            descLbl.Location = new Point(Scaling.Px(14), Scaling.Px(108));
            descLbl.Size = new Size(width - Scaling.Px(28), Scaling.Px(156));
            card.Controls.Add(descLbl);

            Label tipLbl = new Label();
            tipLbl.UseMnemonic = false;
            tipLbl.Text = "Tip: click any value for a dropdown list, or use Left / Right keys.";
            tipLbl.Font = Theme.Small;
            tipLbl.ForeColor = Theme.Muted;
            tipLbl.Location = new Point(Scaling.Px(14), Scaling.Px(270));
            tipLbl.Size = new Size(width - Scaling.Px(28), Scaling.Px(38));
            card.Controls.Add(tipLbl);

            return card;
        }

        static void UpdateInspector(SettingRow row, List<SettingRow> group,
            Label titleLbl, Label valLbl, Label envLbl, Label descLbl)
        {
            foreach (SettingRow r in group) r.IsInspected = (r == row);
            titleLbl.Text = row.Option.Label;
            valLbl.Text = "Current: " + row.SelectedLabel;
            envLbl.Text = row.Option.EnvName;
            string extra = row.Dimmed ? " (NVIDIA GPU required; skipped on this GPU.)" : "";
            descLbl.Text = row.Option.Description + extra;
        }

        void BuildSystemPage()
        {
            Panel page = new Panel();
            page.Size = new Size(Scaling.Px(856), Scaling.Px(612));
            page.Dock = DockStyle.Fill;
            page.AutoScroll = true;
            page.BackColor = Theme.Back;
            page.Visible = false;
            page.HandleCreated += delegate { Native.ApplyDarkScrollBar(page.Handle); };
            pageHost.Controls.Add(page);
            pages["system"] = page;

            int padX = Scaling.Px(28);
            int contentW = Scaling.Px(792);
            int y = Scaling.Px(16);

            // 1. Game folder card
            CardPanel gameCard = new CardPanel();
            gameCard.Location = new Point(padX, y);
            gameCard.Size = new Size(contentW, Scaling.Px(110));
            page.Controls.Add(gameCard);

            Label gKicker = new Label();
            gKicker.Text = "GAME FOLDER (GAME-DIR.TXT)";
            gKicker.Font = Theme.Kicker;
            gKicker.ForeColor = Theme.Muted;
            gKicker.Location = new Point(Scaling.Px(18), Scaling.Px(12));
            gKicker.Size = new Size(Scaling.Px(340), Scaling.Px(16));
            gameCard.Controls.Add(gKicker);

            gamePathLabel = new Label();
            gamePathLabel.UseMnemonic = false;
            gamePathLabel.Font = Theme.Mono;
            gamePathLabel.ForeColor = Theme.Text;
            gamePathLabel.Location = new Point(Scaling.Px(18), Scaling.Px(34));
            gamePathLabel.Size = new Size(contentW - Scaling.Px(186), Scaling.Px(22));
            gamePathLabel.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right;
            gamePathLabel.AutoEllipsis = true;
            gameCard.Controls.Add(gamePathLabel);

            gameStateLabel = new Label();
            gameStateLabel.UseMnemonic = false;
            gameStateLabel.Font = Theme.Small;
            gameStateLabel.ForeColor = Theme.Dim;
            gameStateLabel.Location = new Point(Scaling.Px(18), Scaling.Px(62));
            gameStateLabel.Size = new Size(contentW - Scaling.Px(186), Scaling.Px(36));
            gameStateLabel.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right;
            gameCard.Controls.Add(gameStateLabel);

            ActionButton browseGameBtn = new ActionButton();
            browseGameBtn.Text = "Select Folder...";
            browseGameBtn.Kind = ButtonKind.Primary;
            browseGameBtn.Size = new Size(Scaling.Px(140), Scaling.Px(34));
            browseGameBtn.Location = new Point(contentW - Scaling.Px(158), Scaling.Px(38));
            browseGameBtn.Anchor = AnchorStyles.Top | AnchorStyles.Right;
            browseGameBtn.Click += delegate { BrowseGameDir(); };
            gameCard.Controls.Add(browseGameBtn);

            y += gameCard.Height + Scaling.Px(14);

            // 2. Runtime libraries & Streamline card
            CardPanel libsCard = new CardPanel();
            libsCard.Location = new Point(padX, y);
            libsCard.Size = new Size(contentW, Scaling.Px(116));
            page.Controls.Add(libsCard);

            Label lKicker = new Label();
            lKicker.UseMnemonic = false;
            lKicker.Text = "RUNTIME LIBRARIES & OPTIONAL STREAMLINE";
            lKicker.Font = Theme.Kicker;
            lKicker.ForeColor = Theme.Muted;
            lKicker.Location = new Point(Scaling.Px(18), Scaling.Px(12));
            lKicker.Size = new Size(Scaling.Px(420), Scaling.Px(16));
            libsCard.Controls.Add(lKicker);

            libsSummaryLabel = new Label();
            libsSummaryLabel.UseMnemonic = false;
            libsSummaryLabel.Font = Theme.Body;
            libsSummaryLabel.ForeColor = Theme.Text;
            libsSummaryLabel.Location = new Point(Scaling.Px(18), Scaling.Px(34));
            libsSummaryLabel.Size = new Size(contentW - Scaling.Px(186), Scaling.Px(22));
            libsSummaryLabel.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right;
            libsCard.Controls.Add(libsSummaryLabel);

            streamlinePathLabel = new Label();
            streamlinePathLabel.UseMnemonic = false;
            streamlinePathLabel.AutoEllipsis = true;
            streamlinePathLabel.Font = Theme.Small;
            streamlinePathLabel.ForeColor = Theme.Dim;
            streamlinePathLabel.Location = new Point(Scaling.Px(18), Scaling.Px(62));
            streamlinePathLabel.Size = new Size(contentW - Scaling.Px(186), Scaling.Px(38));
            streamlinePathLabel.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right;
            libsCard.Controls.Add(streamlinePathLabel);

            ActionButton browseSlBtn = new ActionButton();
            browseSlBtn.Text = "Streamline Dir...";
            browseSlBtn.Size = new Size(Scaling.Px(140), Scaling.Px(34));
            browseSlBtn.Location = new Point(contentW - Scaling.Px(158), Scaling.Px(40));
            browseSlBtn.Anchor = AnchorStyles.Top | AnchorStyles.Right;
            browseSlBtn.Click += delegate { BrowseStreamlineDir(); };
            libsCard.Controls.Add(browseSlBtn);

            y += libsCard.Height + Scaling.Px(14);

            // 3. Cache & Maintenance card
            CardPanel cacheCard = new CardPanel();
            cacheCard.Location = new Point(padX, y);
            cacheCard.Size = new Size(contentW, Scaling.Px(136));
            page.Controls.Add(cacheCard);

            Label cKicker = new Label();
            cKicker.UseMnemonic = false;
            cKicker.Text = "CACHE, SAVES & DIAGNOSTICS";
            cKicker.Font = Theme.Kicker;
            cKicker.ForeColor = Theme.Muted;
            cKicker.Location = new Point(Scaling.Px(18), Scaling.Px(12));
            cKicker.Size = new Size(Scaling.Px(360), Scaling.Px(16));
            cacheCard.Controls.Add(cKicker);

            cacheSizeLabel = new Label();
            cacheSizeLabel.UseMnemonic = false;
            cacheSizeLabel.AutoEllipsis = true;
            cacheSizeLabel.Text = "Shader & Pipeline Cache: scanning...";
            cacheSizeLabel.Font = Theme.Body;
            cacheSizeLabel.ForeColor = Theme.Text;
            cacheSizeLabel.Location = new Point(Scaling.Px(18), Scaling.Px(34));
            cacheSizeLabel.Size = new Size(contentW - Scaling.Px(36), Scaling.Px(20));
            cacheSizeLabel.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right;
            cacheCard.Controls.Add(cacheSizeLabel);

            dataSizeLabel = new Label();
            dataSizeLabel.UseMnemonic = false;
            dataSizeLabel.AutoEllipsis = true;
            dataSizeLabel.Text = "Persistent Data & Saves: scanning...";
            dataSizeLabel.Font = Theme.Small;
            dataSizeLabel.ForeColor = Theme.Dim;
            dataSizeLabel.Location = new Point(Scaling.Px(18), Scaling.Px(58));
            dataSizeLabel.Size = new Size(contentW - Scaling.Px(36), Scaling.Px(18));
            dataSizeLabel.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right;
            cacheCard.Controls.Add(dataSizeLabel);

            int cx = Scaling.Px(18);
            int cy = Scaling.Px(90);

            ActionButton openLogsBtn = new ActionButton();
            openLogsBtn.Text = "Open Logs";
            openLogsBtn.Size = new Size(Scaling.Px(112), Scaling.Px(32));
            openLogsBtn.Location = new Point(cx, cy);
            openLogsBtn.Click += delegate { OpenFolder(pkg.LogsDir); };
            cacheCard.Controls.Add(openLogsBtn);
            cx += openLogsBtn.Width + Scaling.Px(10);

            ActionButton openRootBtn = new ActionButton();
            openRootBtn.Text = "Open Folder";
            openRootBtn.Size = new Size(Scaling.Px(118), Scaling.Px(32));
            openRootBtn.Location = new Point(cx, cy);
            openRootBtn.Click += delegate { OpenFolder(pkg.RootDir); };
            cacheCard.Controls.Add(openRootBtn);
            cx += openRootBtn.Width + Scaling.Px(10);

            ActionButton zipLogsBtn = new ActionButton();
            zipLogsBtn.Text = "Export Bug Report";
            zipLogsBtn.Size = new Size(Scaling.Px(150), Scaling.Px(32));
            zipLogsBtn.Location = new Point(cx, cy);
            zipLogsBtn.Click += delegate { RunZipLogs(); };
            cacheCard.Controls.Add(zipLogsBtn);

            clearCacheBtn = new ActionButton();
            clearCacheBtn.Text = "Clear Cache...";
            clearCacheBtn.Kind = ButtonKind.Danger;
            clearCacheBtn.Size = new Size(Scaling.Px(126), Scaling.Px(32));
            clearCacheBtn.Location = new Point(contentW - Scaling.Px(144), cy);
            clearCacheBtn.Anchor = AnchorStyles.Top | AnchorStyles.Right;
            clearCacheBtn.Click += delegate { ConfirmClearCache(); };
            cacheCard.Controls.Add(clearCacheBtn);

            y += cacheCard.Height + Scaling.Px(14);

            // 4. NVIDIA Driver Shader Heap card (hidden on non-NVIDIA PCs so AMD/Intel UI stays clean)
            nvProfileCard = new CardPanel();
            nvProfileCard.Location = new Point(padX, y);
            nvProfileCard.Size = new Size(contentW, Scaling.Px(108));
            nvProfileCard.Visible = hw.IsNvidia;
            page.Controls.Add(nvProfileCard);

            Label nvKicker = new Label();
            nvKicker.Text = "NVIDIA DRIVER SHADER HEAP (ONE-TIME ADMIN SETUP)";
            nvKicker.Font = Theme.Kicker;
            nvKicker.ForeColor = Theme.Muted;
            nvKicker.Location = new Point(Scaling.Px(18), Scaling.Px(12));
            nvKicker.Size = new Size(Scaling.Px(460), Scaling.Px(16));
            nvProfileCard.Controls.Add(nvKicker);

            nvProfileStatusLabel = new Label();
            nvProfileStatusLabel.UseMnemonic = false;
            nvProfileStatusLabel.Text = "Checking NVIDIA driver profile...";
            nvProfileStatusLabel.Font = Theme.Body;
            nvProfileStatusLabel.ForeColor = Theme.Dim;
            nvProfileStatusLabel.Location = new Point(Scaling.Px(18), Scaling.Px(36));
            nvProfileStatusLabel.Size = new Size(contentW - Scaling.Px(210), Scaling.Px(54));
            nvProfileStatusLabel.Anchor = AnchorStyles.Top | AnchorStyles.Left | AnchorStyles.Right;
            nvProfileCard.Controls.Add(nvProfileStatusLabel);

            nvProfileApplyBtn = new ActionButton();
            nvProfileApplyBtn.Text = "Configure Heap (Admin)";
            nvProfileApplyBtn.Size = new Size(Scaling.Px(176), Scaling.Px(34));
            nvProfileApplyBtn.Location = new Point(contentW - Scaling.Px(194), Scaling.Px(36));
            nvProfileApplyBtn.Anchor = AnchorStyles.Top | AnchorStyles.Right;
            nvProfileApplyBtn.Click += delegate { RunNvProfileElevated(); };
            nvProfileCard.Controls.Add(nvProfileApplyBtn);

            Panel bottomSpace = new Panel();
            bottomSpace.Location = new Point(0, (hw.IsNvidia ? nvProfileCard.Bottom : cacheCard.Bottom) + Scaling.Px(16));
            bottomSpace.Size = new Size(10, Scaling.Px(12));
            page.Controls.Add(bottomSpace);

            page.Resize += delegate
            {
                int w = Math.Max(Scaling.Px(640), page.ClientSize.Width - padX * 2);
                gameCard.Width = w;
                libsCard.Width = w;
                cacheCard.Width = w;
                nvProfileCard.Width = w;
            };
        }

        void SyncSettingRowsFromConfig()
        {
            foreach (SettingRow row in allSettingRows)
                row.SelectedIndex = row.Option.IndexOf(config.Get(row.Option.Key, row.Option.DefaultValue));
        }

        void RefreshAllState()
        {
            pkg = PackageStatus.Inspect(rootDir, config.Get("streamline_dir", ""));

            // Rail hardware readout
            railGpuLabel.Text = hw.GpuSummary;
            railMemLabel.Text = string.Format("RAM {0:0} GB | Commit {1:0} GB free", hw.RamGb, hw.CommitAvailGb);
            float usedRatio = hw.CommitLimitGb > 0.1 ? (float)((hw.CommitLimitGb - hw.CommitAvailGb) / hw.CommitLimitGb) : 0f;
            Color barColor = hw.CommitAvailGb >= 16.0 ? Theme.Good : hw.CommitAvailGb >= 8.0 ? Theme.Warn : Theme.Danger;
            railCommitBar.SetValue(usedRatio, barColor);

            // Home banner (only shown when action is needed)
            if (!config.HasValidGameDir)
            {
                setupBannerShown = true;
                setupBannerCard.BorderColor = Theme.Warn;
                setupBannerText.ForeColor = Theme.Warn;
                setupBannerText.Text = "Step 1: Select your Xbox title dump folder containing game_scarlett_master.exe to enable Play.";
                setupBannerBtn.Visible = true;
            }
            else if (hw.CommitLimitGb > 0.1 && hw.CommitAvailGb < 12.0)
            {
                setupBannerShown = true;
                setupBannerCard.BorderColor = Theme.Warn;
                setupBannerText.ForeColor = Theme.Warn;
                setupBannerText.Text = string.Format(System.Globalization.CultureInfo.InvariantCulture,
                    "Low Windows commit headroom ({0:0.0} GB free). Close heavy apps or expand your pagefile to avoid OOM.", hw.CommitAvailGb);
                setupBannerBtn.Visible = false;
            }
            else
            {
                setupBannerShown = false;
            }
            LayoutHomeStack();

            // Hero hardware strip
            heroBuildLabel.Text = pkg.BuildInfo.Length > 0 ? pkg.BuildInfo : "Larp Windows Runtime";
            heroGpuLabel.Text = string.Format("{0}   |   Display: {1}x{2}   |   CPU: {3} threads",
                hw.GpuSummary, hw.ScreenWidth, hw.ScreenHeight, hw.LogicalCores);
            heroMemLabel.Text = string.Format(System.Globalization.CultureInfo.InvariantCulture,
                "System RAM: {0:0.0} GB   |   Commit: {1:0.0} GB limit ({2:0.0} GB available)",
                hw.RamGb, hw.CommitLimitGb, hw.CommitAvailGb);
            heroPadLabel.Text = "Controller: " + hw.ControllerSummary;
            heroPadLabel.ForeColor = hw.HasSonyController || hw.HasXboxController ? Theme.Good : Theme.Dim;

            if (ctlLivePadLabel != null)
            {
                ctlLivePadLabel.Text = hw.ControllerSummary;
                ctlLivePadLabel.ForeColor = hw.HasSonyController || hw.HasXboxController ? Theme.Good : Theme.Dim;
            }

            suppressInputBar = true;
            if (inputQuickBar != null) inputQuickBar.SelectedIndex = config.CurrentInputQuickIndex();
            suppressInputBar = false;

            string activeProf = config.Get("active_profile", "custom");
            foreach (ProfileTile t in profileTiles)
            {
                t.Active = string.Equals(t.ProfileId, activeProf, StringComparison.OrdinalIgnoreCase);
                t.Subtitle = LauncherConfig.DescribeProfile(t.ProfileId, hw, pkg);
            }

            if (!config.HasValidGameDir)
                navButtons["system"].SetBadge("SETUP", Theme.Warn);
            else
                navButtons["system"].SetBadge("", Theme.Good);

            RefreshSummary();
            RefreshSystemLabels();
            RefreshFooter();
        }

        void RefreshSummary()
        {
            if (summaryValues == null) return;
            bool isSeriesX = config.Get("console", "series-x") != "series-s";
            string budget = config.Get("stream_budget", "default");
            summaryValues[0].Text = (isSeriesX ? "Xbox Series X" : "Xbox Series S")
                + (budget == "default" ? "" : " (" + budget + " MB pool)");

            string res = config.Get("resolution", "default");
            string cap = config.Get("frame_rate", "default");
            string capText = cap == "1000" ? "Uncapped" : (cap == "default" ? "F10 default" : cap + " FPS");
            string modeVal = config.Get("display_mode", "default");
            string mode = modeVal == "windowed" ? "Windowed" : modeVal == "borderless" ? "Borderless" : "F10 default";
            summaryValues[1].Text = string.Format("{0} | {1} | {2}", res == "default" ? "Default res" : res, mode, capText);

            string upsc = config.Get("upscaler", "default").ToUpperInvariant();
            string scale = config.Get("upscaler_scale", "default");
            if (hw.IsNvidia)
            {
                string fgBack = config.Get("fg_backend", "default");
                bool useSl = string.Equals(fgBack, "streamline", StringComparison.OrdinalIgnoreCase) && pkg.HasStreamline;
                string preset = config.Get("dlss_preset", "default");
                string presetText = preset == "default" ? "" : (" Preset " + preset.ToUpperInvariant());
                summaryValues[2].Text = string.Format("{0} ({1}){2} | FG: {3}", upsc, scale, presetText, useSl ? "Streamline" : "Default");
            }
            else
            {
                summaryValues[2].Text = string.Format("{0} ({1}) | Sharpen: {2}", upsc, scale, config.Get("sharpening", "default"));
            }

            string waitMs = config.Get("pipeline_wait_ms", "0");
            string waitText = waitMs == "0" ? "Wait: Default" : ("Hitch cap: " + waitMs + "ms");
            string caches = config.Get("cpu_fast_caches", "0") == "1" ? "Exp. Caches ON" : "Standard Caches";
            summaryValues[3].Text = waitText + " | " + caches;

            string ctl = config.Get("controls", "auto");
            string pr = config.Get("prompts", "auto");
            summaryValues[4].Text = string.Format("Mode: {0} | Prompts: {1}", ctl, pr);

            summaryValues[5].Text = config.HasValidGameDir ? config.GameDir : "Not set (open System & Cache)";
            summaryValues[5].ForeColor = config.HasValidGameDir ? Theme.Text : Theme.Warn;
        }

        void RefreshSystemLabels()
        {
            if (gamePathLabel == null) return;
            gamePathLabel.Text = config.GameDir.Length > 0 ? config.GameDir : "(Not set)";
            if (config.HasValidGameDir)
            {
                gameStateLabel.Text = "Verified: game_scarlett_master.exe found.";
                gameStateLabel.ForeColor = Theme.Good;
            }
            else
            {
                gameStateLabel.Text = "Missing game_scarlett_master.exe. Select your Xbox title dump folder to enable Play.";
                gameStateLabel.ForeColor = Theme.Warn;
            }

            List<string> found = new List<string>();
            found.Add(pkg.HasLarpExe ? "larp.exe: OK" : "larp.exe: MISSING");
            found.Add(pkg.HasAgility ? "Agility D3D12: OK" : "Agility D3D12: System");
            if (hw.IsNvidia) found.Add(pkg.HasDlss ? "DLSS: OK" : "DLSS: Not installed");
            found.Add(pkg.HasFsr ? "FSR: OK" : "FSR: Not installed");
            found.Add(pkg.HasShaderReplace ? "Replacements: OK" : "Replacements: None");
            libsSummaryLabel.Text = string.Join("   |   ", found.ToArray());

            if (!hw.IsNvidia)
            {
                streamlinePathLabel.Text = "NVIDIA Streamline is optional and only applies to NVIDIA RTX 40/50 GPUs.";
                streamlinePathLabel.ForeColor = Theme.Muted;
            }
            else if (pkg.HasStreamline)
            {
                streamlinePathLabel.Text = "NVIDIA Streamline active: " + pkg.StreamlineDir;
                streamlinePathLabel.ForeColor = Theme.Good;
            }
            else
            {
                streamlinePathLabel.Text = "NVIDIA Streamline not found (optional). Put sl.interposer.dll + plugins into bin\\streamline or pick a folder.";
                streamlinePathLabel.ForeColor = Theme.Dim;
            }
        }

        void RefreshFooter()
        {
            bool running = runningProc != null && !runningProc.HasExited;
            if (running)
            {
                statusDot.BackColor = Theme.Accent;
                footerStatusLabel.Text = string.Format("{0} running (PID {1}). Press F10 in-game for live settings, F9 for FPS overlay.",
                    isPreloadRun ? "Shader Preload" : "Larp", runningProc.Id);
                footerStatusLabel.ForeColor = Theme.Text;
                playBtn.Text = "Stop Game";
                playBtn.Kind = ButtonKind.Danger;
                playBtn.Enabled = true;
                preloadBtn.Enabled = false;
                if (clearCacheBtn != null) clearCacheBtn.Enabled = false;
                return;
            }

            playBtn.Text = "Play";
            playBtn.Kind = ButtonKind.Primary;
            if (clearCacheBtn != null) clearCacheBtn.Enabled = true;

            if (!pkg.HasLarpExe)
            {
                statusDot.BackColor = Theme.Danger;
                footerStatusLabel.Text = "bin\\larp.exe was not found next to this launcher.";
                footerStatusLabel.ForeColor = Theme.Danger;
                playBtn.Enabled = false;
                preloadBtn.Enabled = false;
            }
            else if (!config.HasValidGameDir)
            {
                statusDot.BackColor = Theme.Warn;
                footerStatusLabel.Text = "Select your game folder to enable Play.";
                footerStatusLabel.ForeColor = Theme.Warn;
                playBtn.Enabled = false;
                preloadBtn.Enabled = false;
            }
            else
            {
                statusDot.BackColor = Theme.Good;
                footerStatusLabel.Text = string.Format("Ready: {0} on {1} ({2}).",
                    config.Get("console", "series-x") == "series-s" ? "Series S" : "Series X",
                    hw.VendorName, hw.ControllerSummary);
                footerStatusLabel.ForeColor = Theme.Dim;
                playBtn.Enabled = true;
                preloadBtn.Enabled = true;
            }
        }

        void StartBackgroundProbes()
        {
            ProbeFolderSizesAsync();
            if (hw.IsNvidia && pkg.HasLarpExe)
                ProbeNvProfileAsync();
        }

        void SafeBeginInvoke(MethodInvoker action)
        {
            if (IsDisposed || !IsHandleCreated) return;
            try { BeginInvoke(action); }
            catch (ObjectDisposedException) { }
            catch (InvalidOperationException) { }
        }

        void ProbeFolderSizesAsync()
        {
            ThreadPool.QueueUserWorkItem(delegate
            {
                int cacheFiles;
                long cacheBytes = PackageStatus.FolderSizeBytes(pkg.CacheDir, out cacheFiles);
                int dataFiles;
                long dataBytes = PackageStatus.FolderSizeBytes(pkg.DataDir, out dataFiles);
                SafeBeginInvoke(delegate
                {
                    if (IsDisposed) return;
                    cacheSizeLabel.Text = string.Format("Shader & Pipeline Cache: {0} ({1} files) in {2}",
                        PackageStatus.FormatBytes(cacheBytes), cacheFiles, pkg.CacheDir);
                    dataSizeLabel.Text = string.Format("Persistent Data & Saves: {0} ({1} files) in {2}",
                        PackageStatus.FormatBytes(dataBytes), dataFiles, pkg.DataDir);
                });
            });
        }

        void ProbeNvProfileAsync()
        {
            if (!pkg.HasLarpExe) return;
            ThreadPool.QueueUserWorkItem(delegate
            {
                CommandCaptureResult res = CommandRunner.Run(
                    pkg.LarpExe, "nv-profile", pkg.RootDir, CommandRunner.NvProfileTimeoutMs);
                string output = res.CombinedOutput;
                string firstLine = res.TimedOut
                    ? "Timed out querying NVIDIA driver profile."
                    : "Unable to query NVIDIA driver profile.";
                Color tone = res.TimedOut ? Theme.Warn : Theme.Dim;
                if (res.Succeeded && !string.IsNullOrEmpty(output))
                {
                    string[] lines = output.Split(new char[] { '\r', '\n' }, StringSplitOptions.RemoveEmptyEntries);
                    List<string> useful = new List<string>();
                    foreach (string l in lines)
                    {
                        string t = l.Trim();
                        if (t.Length == 0 || t.StartsWith("D3D12 runtime:", StringComparison.OrdinalIgnoreCase)) continue;
                        useful.Add(t);
                        if (useful.Count >= 2) break;
                    }
                    if (useful.Count > 0) firstLine = string.Join(" | ", useful.ToArray());
                    if (output.IndexOf("2048", StringComparison.OrdinalIgnoreCase) >= 0 || output.IndexOf("1024", StringComparison.OrdinalIgnoreCase) >= 0)
                        tone = Theme.Good;
                    else
                        tone = Theme.Warn;
                }
                else if (!res.TimedOut && !string.IsNullOrEmpty(output))
                {
                    string[] lines = output.Split(new char[] { '\r', '\n' }, StringSplitOptions.RemoveEmptyEntries);
                    if (lines.Length > 0) firstLine = lines[0].Trim();
                    tone = Theme.Warn;
                }
                SafeBeginInvoke(delegate
                {
                    if (IsDisposed) return;
                    nvProfileStatusLabel.Text = firstLine;
                    nvProfileStatusLabel.ForeColor = tone;
                });
            });
        }

        void OnPlayClicked(object sender, EventArgs e)
        {
            if (runningProc != null && !runningProc.HasExited)
            {
                StopRunningProcess();
                return;
            }
            LaunchRuntime(false);
        }

        void OnPreloadClicked(object sender, EventArgs e)
        {
            if (runningProc != null && !runningProc.HasExited) return;
            LaunchRuntime(true);
        }

        void LaunchRuntime(bool preloadOnly)
        {
            if (!pkg.HasLarpExe || !config.HasValidGameDir)
            {
                RefreshAllState();
                return;
            }

            config.Save();
            SelectPage("home");
            SetLogDrawerOpen(true);

            try
            {
                ProcessStartInfo psi = config.BuildRunStartInfo(hw, pkg, preloadOnly);
                currentLogPath = Path.Combine(pkg.LogsDir, preloadOnly ? "preload.log" : "play.log");
                lock (logLock)
                {
                    if (logWriter != null) { logWriter.Dispose(); logWriter = null; }
                    logWriter = new StreamWriter(currentLogPath, false, new UTF8Encoding(false));
                    logWriter.AutoFlush = true;
                }

                liveLogBox.Clear();
                AppendLog(string.Format("[launcher] Starting {0} ({1} {2})",
                    preloadOnly ? "shader preload" : "Larp", psi.FileName, psi.Arguments));
                AppendLog("[launcher] Log file: " + currentLogPath);

                Process p = new Process();
                p.StartInfo = psi;
                p.EnableRaisingEvents = true;
                p.OutputDataReceived += OnProcOutput;
                p.ErrorDataReceived += OnProcOutput;
                if (!p.Start())
                {
                    AppendLog("[launcher] Failed to start larp.exe.");
                    return;
                }
                p.BeginOutputReadLine();
                p.BeginErrorReadLine();
                runningProc = p;
                isPreloadRun = preloadOnly;
                RefreshFooter();
            }
            catch (Exception ex)
            {
                AppendLog("[launcher] Launch error: " + ex.Message);
                MessageBox.Show(this, "Could not launch larp.exe:\n" + ex.Message,
                    "Larp Launcher", MessageBoxButtons.OK, MessageBoxIcon.Error);
            }
        }

        void OnProcOutput(object sender, DataReceivedEventArgs e)
        {
            if (e.Data == null) return;
            lock (logLock)
            {
                if (logWriter != null)
                {
                    try { logWriter.WriteLine(e.Data); } catch (Exception) { }
                }
                pendingLines.Enqueue(e.Data);
            }
        }

        void OnPollTick(object sender, EventArgs e)
        {
            FlushLogQueue();
            if (runningProc != null && runningProc.HasExited)
            {
                int code = runningProc.ExitCode;
                runningProc.Dispose();
                runningProc = null;
                lock (logLock)
                {
                    if (logWriter != null) { logWriter.Dispose(); logWriter = null; }
                }
                AppendLog(string.Format("[launcher] Process exited with code {0} (0x{1:X}).", code, code));
                RefreshFooter();
                ProbeFolderSizesAsync();
            }
        }

        void FlushLogQueue()
        {
            StringBuilder sb = null;
            lock (logLock)
            {
                while (pendingLines.Count > 0)
                {
                    if (sb == null) sb = new StringBuilder();
                    sb.AppendLine(StripAnsi(pendingLines.Dequeue()));
                }
            }
            if (sb != null && liveLogBox != null)
            {
                if (liveLogBox.TextLength > 60000)
                {
                    string keep = liveLogBox.Text.Substring(liveLogBox.TextLength - 24000);
                    liveLogBox.Text = keep;
                }
                liveLogBox.AppendText(sb.ToString());
                liveLogBox.SelectionStart = liveLogBox.TextLength;
                liveLogBox.ScrollToCaret();
            }
        }

        void AppendLog(string line)
        {
            lock (logLock)
            {
                pendingLines.Enqueue(line);
            }
            FlushLogQueue();
        }

        static string StripAnsi(string s)
        {
            if (string.IsNullOrEmpty(s) || s.IndexOf('\x1B') < 0) return s;
            StringBuilder sb = new StringBuilder(s.Length);
            bool inEsc = false;
            for (int i = 0; i < s.Length; i++)
            {
                char c = s[i];
                if (!inEsc)
                {
                    if (c == '\x1B') inEsc = true;
                    else sb.Append(c);
                }
                else if ((c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z'))
                {
                    inEsc = false;
                }
            }
            return sb.ToString();
        }

        void StopRunningProcess()
        {
            if (runningProc == null || runningProc.HasExited) return;
            try
            {
                AppendLog("[launcher] Requesting graceful shutdown...");
                runningProc.CloseMainWindow();
                if (!runningProc.WaitForExit(3500))
                {
                    AppendLog("[launcher] Terminating process...");
                    runningProc.Kill();
                }
            }
            catch (Exception ex)
            {
                AppendLog("[launcher] Stop error: " + ex.Message);
            }
        }

        void BrowseGameDir()
        {
            using (FolderBrowserDialog dlg = new FolderBrowserDialog())
            {
                dlg.Description = "Select the folder containing game_scarlett_master.exe";
                if (Directory.Exists(config.GameDir)) dlg.SelectedPath = config.GameDir;
                if (dlg.ShowDialog(this) == DialogResult.OK)
                {
                    string chosen = dlg.SelectedPath;
                    if (!File.Exists(Path.Combine(chosen, "game_scarlett_master.exe")))
                    {
                        DialogResult r = MessageBox.Show(this,
                            "game_scarlett_master.exe was not found in:\n" + chosen + "\n\nSave this folder anyway?",
                            "Verify Game Folder", MessageBoxButtons.YesNo, MessageBoxIcon.Warning);
                        if (r != DialogResult.Yes) return;
                    }
                    config.GameDir = chosen;
                    config.Save();
                    RefreshAllState();
                    AppendLog("[launcher] Game folder set to: " + chosen);
                }
            }
        }

        void BrowseStreamlineDir()
        {
            using (FolderBrowserDialog dlg = new FolderBrowserDialog())
            {
                dlg.Description = "Select the folder containing sl.interposer.dll and Streamline plugins";
                if (Directory.Exists(pkg.StreamlineDir)) dlg.SelectedPath = pkg.StreamlineDir;
                if (dlg.ShowDialog(this) == DialogResult.OK)
                {
                    string chosen = dlg.SelectedPath;
                    if (!PackageStatus.HasCompleteStreamline(chosen))
                    {
                        MessageBox.Show(this,
                            "Incomplete Streamline folder. Expected sl.interposer.dll, sl.common.dll, sl.dlss_g.dll, sl.reflex.dll, and sl.pcl.dll.",
                            "Streamline Folder", MessageBoxButtons.OK, MessageBoxIcon.Warning);
                        return;
                    }
                    config.Set("streamline_dir", chosen);
                    config.Save();
                    RefreshAllState();
                    AppendLog("[launcher] Streamline folder set to: " + chosen);
                }
            }
        }

        void RunNvProfileElevated()
        {
            if (!pkg.HasLarpExe) return;
            try
            {
                ProcessStartInfo psi = new ProcessStartInfo(pkg.LarpExe, "nv-profile --install");
                psi.WorkingDirectory = pkg.RootDir;
                psi.UseShellExecute = true;
                psi.Verb = "runas";
                using (Process p = Process.Start(psi))
                {
                    if (p != null) p.WaitForExit();
                }
                ProbeNvProfileAsync();
                AppendLog("[launcher] Ran elevated NVIDIA shader heap setup.");
            }
            catch (Exception ex)
            {
                AppendLog("[launcher] NVIDIA shader heap setup canceled or failed: " + ex.Message);
            }
        }

        void RunZipLogs()
        {
            if (!pkg.HasLarpExe) return;
            if (Interlocked.CompareExchange(ref zipLogsRunning, 1, 0) != 0)
            {
                SetLogDrawerOpen(true);
                AppendLog("[launcher] zip-logs is already running...");
                return;
            }
            SetLogDrawerOpen(true);
            AppendLog("[launcher] Running zip-logs (this may take a while for large logs/captures)...");
            ThreadPool.QueueUserWorkItem(delegate
            {
                CommandCaptureResult res = CommandRunner.Run(
                    pkg.LarpExe, "zip-logs", pkg.RootDir, CommandRunner.ZipLogsTimeoutMs);
                Interlocked.Exchange(ref zipLogsRunning, 0);
                SafeBeginInvoke(delegate
                {
                    if (IsDisposed) return;
                    SetLogDrawerOpen(true);
                    if (res.Succeeded)
                    {
                        AppendLog("[launcher] zip-logs completed: " + (res.CombinedOutput.Length > 0 ? res.CombinedOutput : "ok"));
                        OpenFolder(pkg.LogsDir);
                    }
                    else if (res.TimedOut)
                    {
                        string detail = res.CombinedOutput.Length > 0 ? ("\n" + res.CombinedOutput) : "";
                        AppendLog("[launcher] zip-logs timed out before completing; archive may be incomplete." + detail);
                        MessageBox.Show(this,
                            "Log export timed out before finishing. The archive in logs\\ may be incomplete.",
                            "Zip Logs", MessageBoxButtons.OK, MessageBoxIcon.Warning);
                    }
                    else
                    {
                        string detail = res.CombinedOutput.Length > 0 ? (": " + res.CombinedOutput) : "";
                        AppendLog("[launcher] zip-logs failed (" + res.DescribeFailure() + ")" + detail);
                        MessageBox.Show(this,
                            "Log export failed (" + res.DescribeFailure() + ")." +
                            (res.CombinedOutput.Length > 0 ? ("\n\n" + res.CombinedOutput) : ""),
                            "Zip Logs", MessageBoxButtons.OK, MessageBoxIcon.Error);
                    }
                });
            });
        }

        void ConfirmClearCache()
        {
            DialogResult r = MessageBox.Show(this,
                "Delete compiled shaders and pipeline blobs in:\n" + pkg.CacheDir +
                "\n\nYour saves and settings in data\\ will NOT be touched. Next launch will recompile shaders.",
                "Clear Shader & Pipeline Cache", MessageBoxButtons.YesNo, MessageBoxIcon.Warning);
            if (r != DialogResult.Yes) return;

            try
            {
                if (Directory.Exists(pkg.CacheDir))
                    Directory.Delete(pkg.CacheDir, true);
                Directory.CreateDirectory(pkg.CacheDir);
                AppendLog("[launcher] Cleared cache folder: " + pkg.CacheDir);
                ProbeFolderSizesAsync();
            }
            catch (Exception ex)
            {
                MessageBox.Show(this, "Could not clear cache:\n" + ex.Message,
                    "Clear Cache", MessageBoxButtons.OK, MessageBoxIcon.Error);
            }
        }

        void OpenControlsIni()
        {
            string path = Path.Combine(pkg.RootDir, "controls.ini");
            if (!File.Exists(path))
            {
                string example = Path.Combine(Path.Combine(pkg.RootDir, "docs"), "controls.example.ini");
                if (File.Exists(example))
                {
                    try { File.Copy(example, path); } catch (Exception) { }
                }
                else
                {
                    try { File.WriteAllText(path, "; Larp keyboard & mouse controls\r\n", new UTF8Encoding(false)); }
                    catch (Exception) { }
                }
            }
            OpenFile(path);
        }

        void OpenSettingsIni()
        {
            string found = "";
            if (Directory.Exists(pkg.DataDir))
            {
                try
                {
                    string[] hits = Directory.GetFiles(pkg.DataDir, "settings.ini", SearchOption.AllDirectories);
                    if (hits.Length > 0) found = hits[0];
                }
                catch (Exception) { }
            }
            if (found.Length > 0) OpenFile(found);
            else MessageBox.Show(this, "No settings.ini found in data\\ yet. Launch the game once and press F10 to generate it.",
                "settings.ini", MessageBoxButtons.OK, MessageBoxIcon.Information);
        }

        void OpenLatestLog()
        {
            if (currentLogPath.Length > 0 && File.Exists(currentLogPath))
            {
                OpenFile(currentLogPath);
                return;
            }
            string playLog = Path.Combine(pkg.LogsDir, "play.log");
            if (File.Exists(playLog)) OpenFile(playLog);
            else OpenFolder(pkg.LogsDir);
        }

        static void OpenFile(string path)
        {
            try
            {
                ProcessStartInfo psi = new ProcessStartInfo(path);
                psi.UseShellExecute = true;
                Process.Start(psi);
            }
            catch (Exception) { }
        }

        static void OpenFolder(string path)
        {
            try
            {
                Directory.CreateDirectory(path);
                ProcessStartInfo psi = new ProcessStartInfo("explorer.exe", "\"" + path + "\"");
                psi.UseShellExecute = true;
                Process.Start(psi);
            }
            catch (Exception) { }
        }

        void OnLauncherClosing(object sender, FormClosingEventArgs e)
        {
            if (runningProc != null && !runningProc.HasExited)
            {
                DialogResult r = MessageBox.Show(this,
                    "Larp is still running. Close the launcher without stopping the game?",
                    "Larp Launcher", MessageBoxButtons.YesNo, MessageBoxIcon.Question);
                if (r != DialogResult.Yes)
                {
                    e.Cancel = true;
                    return;
                }
            }
            config.Save();
            lock (logLock)
            {
                if (logWriter != null) { logWriter.Dispose(); logWriter = null; }
            }
        }
    }
}
