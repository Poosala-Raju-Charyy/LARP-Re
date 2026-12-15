// Real Windows hardware, monitor, controller (Sony HID + XInput), memory, and package probing.
// C# 5 compatible (.NET Framework 4.0 csc.exe). GPL-3.0-or-later.
using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Runtime.InteropServices;

namespace LarpLauncher
{
    static class Native
    {
        public const int DWMWA_USE_IMMERSIVE_DARK_MODE = 20;
        public const uint RIDI_DEVICEINFO = 0x2000000B;
        public const uint RIM_TYPEHID = 2;
        public const int SM_CXSCREEN = 0;
        public const int SM_CYSCREEN = 1;

        [DllImport("user32.dll")]
        public static extern bool SetProcessDPIAware();

        [DllImport("user32.dll")]
        public static extern int GetSystemMetrics(int nIndex);

        [DllImport("dwmapi.dll")]
        public static extern int DwmSetWindowAttribute(IntPtr hwnd, int attr, ref int attrValue, int attrSize);

        [DllImport("uxtheme.dll", CharSet = CharSet.Unicode)]
        public static extern int SetWindowTheme(IntPtr hwnd, string pszSubAppName, string pszSubIdList);

        public static void ApplyDarkScrollBar(IntPtr hwnd)
        {
            try { SetWindowTheme(hwnd, "DarkMode_Explorer", null); }
            catch (Exception) { }
        }

        [DllImport("dxgi.dll")]
        public static extern int CreateDXGIFactory1([In] ref Guid iid, out IDxgiFactory1 factory);

        [DllImport("kernel32.dll")]
        public static extern bool GlobalMemoryStatusEx([In, Out] MemoryStatusEx buffer);

        [DllImport("user32.dll", SetLastError = true)]
        public static extern uint GetRawInputDeviceList(IntPtr pRawInputDeviceList, ref uint puiNumDevices, uint cbSize);

        [DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
        public static extern uint GetRawInputDeviceInfo(IntPtr hDevice, uint uiCommand, IntPtr pData, ref uint pcbSize);

        [DllImport("xinput1_4.dll", EntryPoint = "XInputGetState")]
        public static extern uint XInputGetState14(uint dwUserIndex, out XInputState pState);

        [DllImport("xinput9_1_0.dll", EntryPoint = "XInputGetState")]
        public static extern uint XInputGetState910(uint dwUserIndex, out XInputState pState);

        public static void ApplyDarkTitleBar(IntPtr hwnd)
        {
            try
            {
                int one = 1;
                DwmSetWindowAttribute(hwnd, DWMWA_USE_IMMERSIVE_DARK_MODE, ref one, sizeof(int));
            }
            catch (Exception) { }
        }
    }

    [StructLayout(LayoutKind.Sequential)]
    struct XInputGamepad
    {
        public ushort wButtons;
        public byte bLeftTrigger;
        public byte bRightTrigger;
        public short sThumbLX;
        public short sThumbLY;
        public short sThumbRX;
        public short sThumbRY;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct XInputState
    {
        public uint dwPacketNumber;
        public XInputGamepad Gamepad;
    }

    [StructLayout(LayoutKind.Sequential)]
    class MemoryStatusEx
    {
        public uint Length = 64;
        public uint MemoryLoad;
        public ulong TotalPhys;
        public ulong AvailPhys;
        public ulong TotalPageFile;
        public ulong AvailPageFile;
        public ulong TotalVirtual;
        public ulong AvailVirtual;
        public ulong AvailExtendedVirtual;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct DxgiAdapterDesc1
    {
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)]
        public string Description;
        public uint VendorId;
        public uint DeviceId;
        public uint SubSysId;
        public uint Revision;
        public UIntPtr DedicatedVideoMemory;
        public UIntPtr DedicatedSystemMemory;
        public UIntPtr SharedSystemMemory;
        public uint LuidLow;
        public int LuidHigh;
        public uint Flags;
    }

    [ComImport, InterfaceType(ComInterfaceType.InterfaceIsIUnknown), Guid("29038f61-3839-4626-91fd-086879011a05")]
    interface IDxgiAdapter1
    {
        void SetPrivateData();
        void SetPrivateDataInterface();
        void GetPrivateData();
        void GetParent();
        void EnumOutputs();
        void GetDesc();
        void CheckInterfaceSupport();
        [PreserveSig]
        int GetDesc1(out DxgiAdapterDesc1 desc);
    }

    [ComImport, InterfaceType(ComInterfaceType.InterfaceIsIUnknown), Guid("770aae78-f26f-4dba-a829-253c83d1b387")]
    interface IDxgiFactory1
    {
        void SetPrivateData();
        void SetPrivateDataInterface();
        void GetPrivateData();
        void GetParent();
        void EnumAdapters();
        void MakeWindowAssociation();
        void GetWindowAssociation();
        void CreateSwapChain();
        void CreateSoftwareAdapter();
        [PreserveSig]
        int EnumAdapters1(uint index, out IDxgiAdapter1 adapter);
    }

    [StructLayout(LayoutKind.Sequential)]
    struct RawInputDeviceListEntry
    {
        public IntPtr hDevice;
        public uint dwType;
    }

    [StructLayout(LayoutKind.Sequential)]
    struct RidDeviceInfoHid
    {
        public uint cbSize;
        public uint dwType;
        public uint dwVendorId;
        public uint dwProductId;
        public uint dwVersionNumber;
        public ushort usUsagePage;
        public ushort usUsage;
    }

    class HardwareSnapshot
    {
        public string GpuName = "Unknown GPU";
        public uint GpuVendorId;
        public double GpuVramGb;
        public int ScreenWidth = 1920;
        public int ScreenHeight = 1080;
        public int LogicalCores = Environment.ProcessorCount;
        public double RamGb;
        public double CommitLimitGb;
        public double CommitAvailGb;
        public string SonyController = "";
        public bool HasXboxController;

        public bool IsNvidia { get { return GpuVendorId == 0x10DE; } }
        public bool IsAmd { get { return GpuVendorId == 0x1002; } }
        public bool IsIntel { get { return GpuVendorId == 0x8086; } }
        public bool HasSonyController { get { return SonyController.Length > 0; } }

        // RTX 40 (Ada) and RTX 50 (Blackwell) natively support DLSS Frame Generation and Transformer models cleanly.
        public bool IsNvidiaAdaOrNewer
        {
            get
            {
                if (!IsNvidia) return false;
                string n = (GpuName ?? "").ToUpperInvariant();
                return n.Contains("RTX 40") || n.Contains("RTX 50") || n.Contains("RTX PRO 6000") || n.Contains("RTX 6000 ADA");
            }
        }

        // RTX 20 (Turing) and RTX 30 (Ampere) run significantly faster with CNN Preset E than Transformer Preset K/M.
        public bool IsNvidiaTuringOrAmpere
        {
            get
            {
                if (!IsNvidia) return false;
                string n = (GpuName ?? "").ToUpperInvariant();
                return n.Contains("RTX 20") || n.Contains("RTX 30") || n.Contains("RTX A");
            }
        }

        public string VendorName
        {
            get
            {
                if (IsNvidia) return "NVIDIA";
                if (IsAmd) return "AMD";
                if (IsIntel) return "Intel";
                return "GPU";
            }
        }

        public string GpuSummary
        {
            get
            {
                if (GpuVramGb > 0.1)
                    return string.Format(CultureInfo.InvariantCulture, "{0} ({1:0.0} GB VRAM)", GpuName, GpuVramGb);
                return GpuName;
            }
        }

        public string ControllerSummary
        {
            get
            {
                if (HasSonyController) return SonyController + " (Native HID)";
                if (HasXboxController) return "Xbox / XInput Controller";
                return "Keyboard & Mouse";
            }
        }

        // Picks a supported Larp resolution fitting both the desktop display and GPU VRAM.
        public string RecommendedResolution(bool preferPerformance)
        {
            if (ScreenWidth >= 5120 && ScreenHeight >= 1440 && GpuVramGb >= 15.0 && !preferPerformance)
                return "5120x1440";
            if (ScreenWidth >= 3440 && ScreenHeight >= 1440 && GpuVramGb >= 11.0 && !preferPerformance)
                return "3440x1440";
            if (ScreenWidth >= 3840 && ScreenHeight >= 2160 && GpuVramGb >= 15.0 && !preferPerformance)
                return "3840x2160";
            if (ScreenWidth >= 2560 && ScreenHeight >= 1440 && GpuVramGb >= 10.5 && !preferPerformance)
                return "2560x1440";
            if (ScreenWidth >= 1920 && ScreenHeight >= 1080)
                return "1920x1080";
            return "default";
        }

        public static HardwareSnapshot Detect()
        {
            HardwareSnapshot snap = new HardwareSnapshot();
            DetectDisplay(snap);
            DetectGpu(snap);
            DetectMemory(snap);
            snap.RescanControllers();
            return snap;
        }

        public void RescanControllers()
        {
            SonyController = DetectSonyController();
            HasXboxController = DetectXboxController();
        }

        static void DetectDisplay(HardwareSnapshot snap)
        {
            try
            {
                int w = Native.GetSystemMetrics(Native.SM_CXSCREEN);
                int h = Native.GetSystemMetrics(Native.SM_CYSCREEN);
                if (w >= 640 && h >= 480)
                {
                    snap.ScreenWidth = w;
                    snap.ScreenHeight = h;
                }
            }
            catch (Exception) { }
        }

        static void DetectGpu(HardwareSnapshot snap)
        {
            IDxgiFactory1 factory = null;
            try
            {
                Guid iid = new Guid("770aae78-f26f-4dba-a829-253c83d1b387");
                if (Native.CreateDXGIFactory1(ref iid, out factory) != 0 || factory == null)
                    return;

                ulong bestVram = 0;
                uint idx = 0;
                while (true)
                {
                    IDxgiAdapter1 adapter = null;
                    int hr = factory.EnumAdapters1(idx++, out adapter);
                    if (hr != 0 || adapter == null) break;
                    try
                    {
                        DxgiAdapterDesc1 desc;
                        if (adapter.GetDesc1(out desc) == 0)
                        {
                            // Skip WARP / software adapters (DXGI_ADAPTER_FLAG_SOFTWARE = 2)
                            if ((desc.Flags & 2u) != 0) continue;
                            ulong vram = desc.DedicatedVideoMemory.ToUInt64();
                            if (vram >= bestVram)
                            {
                                bestVram = vram;
                                snap.GpuName = (desc.Description ?? "").Trim();
                                snap.GpuVendorId = desc.VendorId;
                                snap.GpuVramGb = vram / 1073741824.0;
                            }
                        }
                    }
                    finally
                    {
                        Marshal.ReleaseComObject(adapter);
                    }
                }
            }
            catch (Exception) { }
            finally
            {
                if (factory != null) Marshal.ReleaseComObject(factory);
            }
        }

        static void DetectMemory(HardwareSnapshot snap)
        {
            try
            {
                MemoryStatusEx mem = new MemoryStatusEx();
                if (Native.GlobalMemoryStatusEx(mem))
                {
                    snap.RamGb = mem.TotalPhys / 1073741824.0;
                    snap.CommitLimitGb = mem.TotalPageFile / 1073741824.0;
                    snap.CommitAvailGb = mem.AvailPageFile / 1073741824.0;
                }
            }
            catch (Exception) { }
        }

        public static string DetectSonyController()
        {
            IntPtr listPtr = IntPtr.Zero;
            IntPtr infoPtr = IntPtr.Zero;
            try
            {
                uint count = 0;
                uint entrySize = (uint)Marshal.SizeOf(typeof(RawInputDeviceListEntry));
                if (Native.GetRawInputDeviceList(IntPtr.Zero, ref count, entrySize) != 0 || count == 0)
                    return "";

                listPtr = Marshal.AllocHGlobal((int)(count * entrySize));
                uint fetched = Native.GetRawInputDeviceList(listPtr, ref count, entrySize);
                if (fetched == uint.MaxValue) return "";

                int infoBufSize = 64;
                infoPtr = Marshal.AllocHGlobal(infoBufSize);
                for (uint i = 0; i < fetched; i++)
                {
                    IntPtr cur = new IntPtr(listPtr.ToInt64() + (long)(i * entrySize));
                    RawInputDeviceListEntry entry = (RawInputDeviceListEntry)Marshal.PtrToStructure(cur, typeof(RawInputDeviceListEntry));
                    if (entry.dwType != Native.RIM_TYPEHID) continue;

                    uint reqSize = 0;
                    Native.GetRawInputDeviceInfo(entry.hDevice, Native.RIDI_DEVICEINFO, IntPtr.Zero, ref reqSize);
                    if (reqSize == 0 || reqSize > (uint)infoBufSize) continue;

                    uint size = reqSize;
                    Marshal.WriteInt32(infoPtr, (int)reqSize);
                    uint res = Native.GetRawInputDeviceInfo(entry.hDevice, Native.RIDI_DEVICEINFO, infoPtr, ref size);
                    if (res == uint.MaxValue) continue;

                    RidDeviceInfoHid hid = (RidDeviceInfoHid)Marshal.PtrToStructure(infoPtr, typeof(RidDeviceInfoHid));
                    if (hid.dwVendorId == 0x054C)
                    {
                        if (hid.dwProductId == 0x0CE6) return "DualSense";
                        if (hid.dwProductId == 0x0DF2) return "DualSense Edge";
                        if (hid.dwProductId == 0x09CC || hid.dwProductId == 0x05C4 || hid.dwProductId == 0x0BA0)
                            return "DualShock 4";
                    }
                }
            }
            catch (Exception) { }
            finally
            {
                if (infoPtr != IntPtr.Zero) Marshal.FreeHGlobal(infoPtr);
                if (listPtr != IntPtr.Zero) Marshal.FreeHGlobal(listPtr);
            }
            return "";
        }

        public static bool DetectXboxController()
        {
            for (uint i = 0; i < 4; i++)
            {
                try
                {
                    XInputState st;
                    if (Native.XInputGetState14(i, out st) == 0) return true;
                }
                catch (DllNotFoundException)
                {
                    try
                    {
                        XInputState st;
                        if (Native.XInputGetState910(i, out st) == 0) return true;
                    }
                    catch (Exception) { return false; }
                }
                catch (Exception) { return false; }
            }
            return false;
        }
    }

    class PackageStatus
    {
        public string RootDir;
        public string BinDir;
        public string LarpExe;
        public string CacheDir;
        public string DataDir;
        public string LogsDir;
        public string BuildInfo = "";
        public string StreamlineDir = "";

        public bool HasLarpExe;
        public bool HasDlss;
        public bool HasDlssG;
        public bool HasFsr;
        public bool HasStreamline;
        public bool HasAgility;
        public bool HasShaderReplace;

        public static PackageStatus Inspect(string rootDir, string configuredStreamlineDir)
        {
            PackageStatus st = new PackageStatus();
            st.RootDir = rootDir;
            st.BinDir = Path.Combine(rootDir, "bin");
            if (!Directory.Exists(st.BinDir) && File.Exists(Path.Combine(rootDir, "larp.exe")))
                st.BinDir = rootDir;

            st.LarpExe = Path.Combine(st.BinDir, "larp.exe");
            st.HasLarpExe = File.Exists(st.LarpExe);
            st.CacheDir = Path.Combine(rootDir, "cache");
            st.DataDir = Path.Combine(rootDir, "data");
            st.LogsDir = Path.Combine(rootDir, "logs");

            string buildInfoPath = Path.Combine(rootDir, "BUILD_INFO.txt");
            if (File.Exists(buildInfoPath))
            {
                try { st.BuildInfo = File.ReadAllText(buildInfoPath).Trim(); }
                catch (Exception) { }
            }

            string dlssDir = Path.Combine(st.BinDir, "dlss");
            st.HasDlss = File.Exists(Path.Combine(dlssDir, "nvngx_dlss.dll"))
                || File.Exists(Path.Combine(st.BinDir, "nvngx_dlss.dll"));
            st.HasDlssG = File.Exists(Path.Combine(dlssDir, "nvngx_dlssg.dll"))
                || File.Exists(Path.Combine(st.BinDir, "nvngx_dlssg.dll"));

            string fsrDir = Path.Combine(st.BinDir, "fsr");
            st.HasFsr = File.Exists(Path.Combine(fsrDir, "amd_fidelityfx_loader_dx12.dll"))
                || File.Exists(Path.Combine(fsrDir, "amd_fidelityfx_upscaler_dx12.dll"))
                || File.Exists(Path.Combine(st.BinDir, "amd_fidelityfx_loader_dx12.dll"))
                || File.Exists(Path.Combine(st.BinDir, "amd_fidelityfx_upscaler_dx12.dll"));

            st.HasAgility = File.Exists(Path.Combine(Path.Combine(st.BinDir, "D3D12"), "D3D12Core.dll"));
            string srDir = Path.Combine(st.BinDir, "shader-replace");
            st.HasShaderReplace = Directory.Exists(srDir) && Directory.GetFiles(srDir, "*.dxil").Length > 0;

            List<string> slCandidates = new List<string>();
            if (!string.IsNullOrEmpty(configuredStreamlineDir)) slCandidates.Add(configuredStreamlineDir.Trim());
            slCandidates.Add(Path.Combine(st.BinDir, "streamline"));
            slCandidates.Add(dlssDir);
            foreach (string cand in slCandidates)
            {
                if (HasCompleteStreamline(cand))
                {
                    st.StreamlineDir = cand;
                    st.HasStreamline = true;
                    break;
                }
            }
            return st;
        }

        public static bool HasCompleteStreamline(string dir)
        {
            if (string.IsNullOrEmpty(dir) || !Directory.Exists(dir)) return false;
            string[] req = new string[] { "sl.interposer.dll", "sl.common.dll", "sl.dlss_g.dll", "sl.reflex.dll", "sl.pcl.dll" };
            foreach (string f in req)
            {
                if (!File.Exists(Path.Combine(dir, f))) return false;
            }
            return true;
        }

        // Fast, non-recursive probe of immediate parent & sibling folders for game_scarlett_master.exe.
        public static string TryFindGameDir(string rootDir)
        {
            try
            {
                DirectoryInfo parent = Directory.GetParent(rootDir);
                if (parent == null || !parent.Exists) return "";
                foreach (DirectoryInfo sibling in parent.GetDirectories())
                {
                    if (File.Exists(Path.Combine(sibling.FullName, "game_scarlett_master.exe")))
                        return sibling.FullName;
                }
            }
            catch (Exception) { }
            return "";
        }

        public static long FolderSizeBytes(string path, out int fileCount)
        {
            fileCount = 0;
            if (!Directory.Exists(path)) return 0;
            long total = 0;
            Stack<string> stack = new Stack<string>();
            stack.Push(path);
            while (stack.Count > 0)
            {
                string cur = stack.Pop();
                try
                {
                    foreach (string file in Directory.GetFiles(cur))
                    {
                        try { total += new FileInfo(file).Length; fileCount++; }
                        catch (Exception) { }
                    }
                    foreach (string sub in Directory.GetDirectories(cur))
                        stack.Push(sub);
                }
                catch (Exception) { }
            }
            return total;
        }

        public static string FormatBytes(long bytes)
        {
            if (bytes >= 1073741824L) return string.Format(CultureInfo.InvariantCulture, "{0:0.00} GB", bytes / 1073741824.0);
            if (bytes >= 1048576L) return string.Format(CultureInfo.InvariantCulture, "{0:0.0} MB", bytes / 1048576.0);
            if (bytes >= 1024L) return string.Format(CultureInfo.InvariantCulture, "{0:0.0} KB", bytes / 1024.0);
            return bytes + " B";
        }
    }
}
