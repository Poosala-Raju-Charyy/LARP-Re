// Theme, DPI scaling, vector glyphs, and custom-painted controls for Larp Launcher.
// C# 5 compatible (.NET Framework 4.0 csc.exe). GPL-3.0-or-later.
using System;
using System.Drawing;
using System.Drawing.Drawing2D;
using System.Windows.Forms;

namespace LarpLauncher
{
    static class Scaling
    {
        static float factor = 0f;

        public static float Factor
        {
            get
            {
                if (factor <= 0f)
                {
                    using (Graphics g = Graphics.FromHwnd(IntPtr.Zero))
                    {
                        factor = Math.Max(1.0f, g.DpiX / 96.0f);
                    }
                }
                return factor;
            }
        }

        public static int Px(int px)
        {
            return (int)Math.Round(px * Factor);
        }

        public static Font Font(string family, float pt, FontStyle style)
        {
            return new Font(family, pt, style, GraphicsUnit.Point);
        }
    }

    static class Theme
    {
        // Warm obsidian + stone charcoal palette with one deliberate coral-amber accent.
        // All text/background pairs verified >= 4.5:1 WCAG AA contrast.
        public static readonly Color Back = Color.FromArgb(16, 16, 21);
        public static readonly Color Rail = Color.FromArgb(21, 21, 28);
        public static readonly Color Panel = Color.FromArgb(27, 27, 36);
        public static readonly Color Surface = Color.FromArgb(35, 35, 47);
        public static readonly Color SurfaceHover = Color.FromArgb(44, 44, 59);
        public static readonly Color SurfaceActive = Color.FromArgb(52, 42, 40);
        public static readonly Color Border = Color.FromArgb(50, 50, 66);
        public static readonly Color BorderStrong = Color.FromArgb(74, 74, 96);

        // Text on Panel (#1B1B24): Text=15.4:1, Dim=8.2:1, Muted=5.3:1 (all pass WCAG AA).
        public static readonly Color Text = Color.FromArgb(243, 241, 236);
        public static readonly Color Dim = Color.FromArgb(182, 178, 170);
        public static readonly Color Muted = Color.FromArgb(146, 142, 134);

        // Single focal accent: luminous warm coral-amber with dark obsidian ink (6.6:1 contrast).
        public static readonly Color Accent = Color.FromArgb(240, 125, 70);
        public static readonly Color AccentHover = Color.FromArgb(248, 146, 95);
        public static readonly Color AccentPressed = Color.FromArgb(216, 104, 50);
        public static readonly Color AccentInk = Color.FromArgb(16, 16, 21);
        public static readonly Color FocusRing = Color.FromArgb(244, 200, 152);

        // Semantic status colors (always paired with text, never color-only).
        public static readonly Color Good = Color.FromArgb(74, 222, 128);
        public static readonly Color Warn = Color.FromArgb(251, 191, 36);
        public static readonly Color Danger = Color.FromArgb(248, 113, 113);
        public static readonly Color DangerFill = Color.FromArgb(204, 62, 62);
        public static readonly Color DangerHover = Color.FromArgb(224, 78, 78);

        public static readonly Font Brand = Scaling.Font("Segoe UI", 16.5f, FontStyle.Bold);
        public static readonly Font PageTitle = Scaling.Font("Segoe UI", 15.5f, FontStyle.Bold);
        public static readonly Font SectionTitle = Scaling.Font("Segoe UI Semibold", 10.5f, FontStyle.Bold);
        public static readonly Font Body = Scaling.Font("Segoe UI", 9.5f, FontStyle.Regular);
        public static readonly Font BodyBold = Scaling.Font("Segoe UI Semibold", 9.5f, FontStyle.Bold);
        public static readonly Font Small = Scaling.Font("Segoe UI", 8.5f, FontStyle.Regular);
        public static readonly Font SmallBold = Scaling.Font("Segoe UI Semibold", 8.5f, FontStyle.Bold);
        public static readonly Font Kicker = Scaling.Font("Segoe UI Semibold", 8f, FontStyle.Bold);
        public static readonly Font Mono = Scaling.Font("Consolas", 8.5f, FontStyle.Regular);
    }

    enum NavIcon
    {
        Play,
        Sliders,
        Gamepad,
        Tools
    }

    static class Draw
    {
        public static GraphicsPath RoundRect(Rectangle bounds, int radius)
        {
            GraphicsPath path = new GraphicsPath();
            int w = Math.Max(1, bounds.Width);
            int h = Math.Max(1, bounds.Height);
            int d = Math.Min(Math.Max(1, radius * 2), Math.Min(w, h));
            if (d <= 2)
            {
                path.AddRectangle(bounds);
                return path;
            }
            Rectangle arc = new Rectangle(bounds.X, bounds.Y, d, d);
            path.AddArc(arc, 180, 90);
            arc.X = bounds.Right - d;
            path.AddArc(arc, 270, 90);
            arc.Y = bounds.Bottom - d;
            path.AddArc(arc, 0, 90);
            arc.X = bounds.Left;
            path.AddArc(arc, 90, 90);
            path.CloseFigure();
            return path;
        }

        public static void FillRoundRect(Graphics g, Brush brush, Rectangle bounds, int radius)
        {
            using (GraphicsPath path = RoundRect(bounds, radius))
                g.FillPath(brush, path);
        }

        public static void DrawRoundRect(Graphics g, Pen pen, Rectangle bounds, int radius)
        {
            using (GraphicsPath path = RoundRect(bounds, radius))
                g.DrawPath(pen, path);
        }

        public static void DrawNavGlyph(Graphics g, NavIcon icon, Rectangle box, Color color)
        {
            g.SmoothingMode = SmoothingMode.AntiAlias;
            float x = box.X;
            float y = box.Y;
            float w = box.Width;
            float h = box.Height;
            using (Pen pen = new Pen(color, Math.Max(1.4f, Scaling.Factor * 1.4f)))
            using (SolidBrush brush = new SolidBrush(color))
            {
                pen.StartCap = LineCap.Round;
                pen.EndCap = LineCap.Round;
                pen.LineJoin = LineJoin.Round;

                if (icon == NavIcon.Play)
                {
                    PointF[] tri = new PointF[]
                    {
                        new PointF(x + w * 0.24f, y + h * 0.16f),
                        new PointF(x + w * 0.84f, y + h * 0.50f),
                        new PointF(x + w * 0.24f, y + h * 0.84f)
                    };
                    g.FillPolygon(brush, tri);
                }
                else if (icon == NavIcon.Sliders)
                {
                    float y1 = y + h * 0.25f;
                    float y2 = y + h * 0.52f;
                    float y3 = y + h * 0.79f;
                    g.DrawLine(pen, x + w * 0.12f, y1, x + w * 0.88f, y1);
                    g.DrawLine(pen, x + w * 0.12f, y2, x + w * 0.88f, y2);
                    g.DrawLine(pen, x + w * 0.12f, y3, x + w * 0.88f, y3);
                    float r = w * 0.12f;
                    g.FillEllipse(brush, x + w * 0.34f - r, y1 - r, r * 2f, r * 2f);
                    g.FillEllipse(brush, x + w * 0.68f - r, y2 - r, r * 2f, r * 2f);
                    g.FillEllipse(brush, x + w * 0.44f - r, y3 - r, r * 2f, r * 2f);
                }
                else if (icon == NavIcon.Gamepad)
                {
                    Rectangle body = new Rectangle((int)(x + w * 0.08f), (int)(y + h * 0.24f),
                        Math.Max(6, (int)(w * 0.84f)), Math.Max(6, (int)(h * 0.54f)));
                    DrawRoundRect(g, pen, body, (int)(h * 0.22f));
                    // D-pad cross on left
                    float cx = x + w * 0.31f;
                    float cy = y + h * 0.51f;
                    float arm = w * 0.10f;
                    g.DrawLine(pen, cx - arm, cy, cx + arm, cy);
                    g.DrawLine(pen, cx, cy - arm, cx, cy + arm);
                    // Two face buttons on right
                    float r = Math.Max(1.3f, w * 0.07f);
                    g.FillEllipse(brush, x + w * 0.64f - r, y + h * 0.44f - r, r * 2f, r * 2f);
                    g.FillEllipse(brush, x + w * 0.75f - r, y + h * 0.57f - r, r * 2f, r * 2f);
                }
                else
                {
                    // Folder outline
                    PointF[] pts = new PointF[]
                    {
                        new PointF(x + w * 0.12f, y + h * 0.24f),
                        new PointF(x + w * 0.42f, y + h * 0.24f),
                        new PointF(x + w * 0.50f, y + h * 0.36f),
                        new PointF(x + w * 0.88f, y + h * 0.36f),
                        new PointF(x + w * 0.88f, y + h * 0.80f),
                        new PointF(x + w * 0.12f, y + h * 0.80f)
                    };
                    g.DrawPolygon(pen, pts);
                }
            }
        }
    }

    class CardPanel : Panel
    {
        Color borderColor = Theme.Border;

        public CardPanel()
        {
            SetStyle(ControlStyles.AllPaintingInWmPaint | ControlStyles.UserPaint |
                ControlStyles.OptimizedDoubleBuffer | ControlStyles.ResizeRedraw, true);
            BackColor = Theme.Panel;
        }

        public Color BorderColor
        {
            get { return borderColor; }
            set { borderColor = value; Invalidate(); }
        }

        protected override void OnPaintBackground(PaintEventArgs e)
        {
            Color bg = Parent != null ? Parent.BackColor : Theme.Back;
            using (SolidBrush b = new SolidBrush(bg))
                e.Graphics.FillRectangle(b, ClientRectangle);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            Rectangle rect = new Rectangle(0, 0, Width - 1, Height - 1);
            int r = Scaling.Px(8);

            using (SolidBrush fill = new SolidBrush(BackColor))
                Draw.FillRoundRect(g, fill, rect, r);
            using (Pen border = new Pen(borderColor, 1f))
                Draw.DrawRoundRect(g, border, rect, r);
        }
    }

    class NavButton : Control
    {
        bool selected;
        bool hovered;
        NavIcon icon = NavIcon.Play;
        string badge = "";
        Color badgeColor = Theme.Warn;

        public NavButton()
        {
            SetStyle(ControlStyles.AllPaintingInWmPaint | ControlStyles.UserPaint |
                ControlStyles.OptimizedDoubleBuffer | ControlStyles.ResizeRedraw | ControlStyles.Selectable, true);
            Cursor = Cursors.Hand;
            TabStop = true;
            Size = new Size(Scaling.Px(196), Scaling.Px(40));
        }

        public NavIcon Icon
        {
            get { return icon; }
            set { icon = value; Invalidate(); }
        }

        public bool Selected
        {
            get { return selected; }
            set
            {
                if (selected == value) return;
                selected = value;
                Invalidate();
            }
        }

        public void SetBadge(string text, Color color)
        {
            badge = text ?? "";
            badgeColor = color;
            Invalidate();
        }

        protected override void OnMouseEnter(EventArgs e) { hovered = true; Invalidate(); base.OnMouseEnter(e); }
        protected override void OnMouseLeave(EventArgs e) { hovered = false; Invalidate(); base.OnMouseLeave(e); }
        protected override void OnMouseDown(MouseEventArgs e) { if (e.Button == MouseButtons.Left) Focus(); base.OnMouseDown(e); }
        protected override void OnGotFocus(EventArgs e) { Invalidate(); base.OnGotFocus(e); }
        protected override void OnLostFocus(EventArgs e) { Invalidate(); base.OnLostFocus(e); }

        protected override void OnKeyDown(KeyEventArgs e)
        {
            if (e.KeyCode == Keys.Enter || e.KeyCode == Keys.Space)
            {
                OnClick(EventArgs.Empty);
                e.Handled = true;
            }
            base.OnKeyDown(e);
        }

        protected override void OnPaintBackground(PaintEventArgs e)
        {
            Color bg = Parent != null ? Parent.BackColor : Theme.Rail;
            using (SolidBrush b = new SolidBrush(bg))
                e.Graphics.FillRectangle(b, ClientRectangle);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            Rectangle rect = new Rectangle(0, 0, Width - 1, Height - 1);
            int r = Scaling.Px(6);

            if (selected)
            {
                using (SolidBrush bg = new SolidBrush(Theme.SurfaceActive))
                    Draw.FillRoundRect(g, bg, rect, r);
                using (Pen border = new Pen(Color.FromArgb(110, Theme.Accent), 1f))
                    Draw.DrawRoundRect(g, border, rect, r);
                // Real state indicator for active tab
                Rectangle bar = new Rectangle(Scaling.Px(3), Scaling.Px(9), Scaling.Px(3), Math.Max(8, Height - Scaling.Px(18)));
                using (SolidBrush bb = new SolidBrush(Theme.Accent))
                    Draw.FillRoundRect(g, bb, bar, 2);
            }
            else if (hovered)
            {
                using (SolidBrush bg = new SolidBrush(Theme.Surface))
                    Draw.FillRoundRect(g, bg, rect, r);
            }

            if (Focused)
            {
                using (Pen fp = new Pen(Theme.FocusRing, 1.5f))
                    Draw.DrawRoundRect(g, fp, Rectangle.Inflate(rect, -1, -1), Math.Max(2, r - 1));
            }

            int glyphSize = Scaling.Px(15);
            Rectangle glyphRect = new Rectangle(Scaling.Px(14), (Height - glyphSize) / 2, glyphSize, glyphSize);
            Color glyphColor = selected ? Theme.Accent : hovered ? Theme.Text : Theme.Dim;
            Draw.DrawNavGlyph(g, icon, glyphRect, glyphColor);

            int rightPad = Scaling.Px(10);
            if (badge.Length > 0)
            {
                Size bs = TextRenderer.MeasureText(badge, Theme.Kicker);
                int bw = bs.Width + Scaling.Px(10);
                int bh = Math.Max(Scaling.Px(18), Height - Scaling.Px(20));
                Rectangle bRect = new Rectangle(Width - bw - Scaling.Px(8), (Height - bh) / 2, bw, bh);
                using (SolidBrush bb = new SolidBrush(Color.FromArgb(30, badgeColor)))
                    Draw.FillRoundRect(g, bb, bRect, Scaling.Px(4));
                using (Pen bp = new Pen(Color.FromArgb(135, badgeColor), 1f))
                    Draw.DrawRoundRect(g, bp, bRect, Scaling.Px(4));
                TextRenderer.DrawText(g, badge, Theme.Kicker, bRect, badgeColor,
                    TextFormatFlags.VerticalCenter | TextFormatFlags.HorizontalCenter | TextFormatFlags.NoPrefix);
                rightPad += bw + Scaling.Px(6);
            }

            Font tf = selected ? Theme.BodyBold : Theme.Body;
            Color tc = selected ? Theme.Text : hovered ? Theme.Text : Theme.Dim;
            int textX = glyphRect.Right + Scaling.Px(10);
            Rectangle textRect = new Rectangle(textX, 0, Math.Max(20, Width - textX - rightPad), Height);
            TextRenderer.DrawText(g, Text, tf, textRect, tc,
                TextFormatFlags.VerticalCenter | TextFormatFlags.EndEllipsis | TextFormatFlags.NoPrefix);
        }
    }

    enum ButtonKind
    {
        Primary,
        Secondary,
        Danger
    }

    class ActionButton : Control
    {
        ButtonKind kind = ButtonKind.Secondary;
        bool hovered;
        bool pressed;

        public ActionButton()
        {
            SetStyle(ControlStyles.AllPaintingInWmPaint | ControlStyles.UserPaint |
                ControlStyles.OptimizedDoubleBuffer | ControlStyles.ResizeRedraw | ControlStyles.Selectable, true);
            Cursor = Cursors.Hand;
            TabStop = true;
            Size = new Size(Scaling.Px(124), Scaling.Px(34));
        }

        public ButtonKind Kind
        {
            get { return kind; }
            set { kind = value; Invalidate(); }
        }

        protected override void OnMouseEnter(EventArgs e) { hovered = true; Invalidate(); base.OnMouseEnter(e); }
        protected override void OnMouseLeave(EventArgs e) { hovered = false; pressed = false; Invalidate(); base.OnMouseLeave(e); }
        protected override void OnMouseDown(MouseEventArgs e)
        {
            if (e.Button == MouseButtons.Left && Enabled) { pressed = true; Focus(); Invalidate(); }
            base.OnMouseDown(e);
        }
        protected override void OnMouseUp(MouseEventArgs e) { pressed = false; Invalidate(); base.OnMouseUp(e); }
        protected override void OnGotFocus(EventArgs e) { Invalidate(); base.OnGotFocus(e); }
        protected override void OnLostFocus(EventArgs e) { Invalidate(); base.OnLostFocus(e); }
        protected override void OnEnabledChanged(EventArgs e)
        {
            Cursor = Enabled ? Cursors.Hand : Cursors.Default;
            Invalidate();
            base.OnEnabledChanged(e);
        }

        protected override void OnKeyDown(KeyEventArgs e)
        {
            if (Enabled && (e.KeyCode == Keys.Enter || e.KeyCode == Keys.Space))
            {
                OnClick(EventArgs.Empty);
                e.Handled = true;
            }
            base.OnKeyDown(e);
        }

        protected override void OnPaintBackground(PaintEventArgs e)
        {
            Color bg = Parent != null ? Parent.BackColor : Theme.Panel;
            using (SolidBrush b = new SolidBrush(bg))
                e.Graphics.FillRectangle(b, ClientRectangle);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            Rectangle rect = new Rectangle(0, 0, Width - 1, Height - 1);
            int r = Scaling.Px(kind == ButtonKind.Primary ? 7 : 6);

            Color fill;
            Color border;
            Color textColor;

            if (!Enabled)
            {
                fill = Theme.Surface;
                border = Theme.Border;
                textColor = Theme.Muted;
            }
            else if (kind == ButtonKind.Primary)
            {
                fill = pressed ? Theme.AccentPressed : hovered ? Theme.AccentHover : Theme.Accent;
                border = fill;
                textColor = Theme.AccentInk;
            }
            else if (kind == ButtonKind.Danger)
            {
                fill = pressed ? Color.FromArgb(170, 46, 46) : hovered ? Theme.DangerHover : Theme.DangerFill;
                border = fill;
                textColor = Color.White;
            }
            else
            {
                fill = pressed ? Theme.Panel : hovered ? Theme.SurfaceHover : Theme.Surface;
                border = hovered ? Theme.BorderStrong : Theme.Border;
                textColor = Theme.Text;
            }

            using (SolidBrush sb = new SolidBrush(fill))
                Draw.FillRoundRect(g, sb, rect, r);
            using (Pen pb = new Pen(border, 1f))
                Draw.DrawRoundRect(g, pb, rect, r);

            if (Focused && Enabled)
            {
                using (Pen fp = new Pen(Theme.FocusRing, 1.5f))
                    Draw.DrawRoundRect(g, fp, Rectangle.Inflate(rect, -2, -2), Math.Max(2, r - 2));
            }

            Font font = kind == ButtonKind.Primary ? Theme.BodyBold : Theme.Body;
            TextRenderer.DrawText(g, Text, font, rect, textColor,
                TextFormatFlags.HorizontalCenter | TextFormatFlags.VerticalCenter | TextFormatFlags.EndEllipsis | TextFormatFlags.NoPrefix);
        }
    }

    // Horizontal segmented selector (1-click Input Mode bar, Graphics category filter bar).
    class SegmentBar : Control
    {
        string[] items = new string[0];
        int selectedIndex = 0;
        int hoveredIndex = -1;

        public event EventHandler SelectedIndexChanged;

        public SegmentBar()
        {
            SetStyle(ControlStyles.AllPaintingInWmPaint | ControlStyles.UserPaint |
                ControlStyles.OptimizedDoubleBuffer | ControlStyles.ResizeRedraw | ControlStyles.Selectable, true);
            Cursor = Cursors.Hand;
            TabStop = true;
            Size = new Size(Scaling.Px(340), Scaling.Px(32));
        }

        public string[] Items
        {
            get { return items; }
            set
            {
                items = value ?? new string[0];
                if (selectedIndex >= items.Length) selectedIndex = 0;
                Invalidate();
            }
        }

        public int SelectedIndex
        {
            get { return selectedIndex; }
            set
            {
                int clamped = items.Length == 0 ? 0 : Math.Max(0, Math.Min(items.Length - 1, value));
                if (clamped == selectedIndex) return;
                selectedIndex = clamped;
                Invalidate();
            }
        }

        int IndexAt(int x)
        {
            if (items.Length == 0 || Width <= 0) return -1;
            int idx = (x * items.Length) / Width;
            if (idx < 0 || idx >= items.Length) return -1;
            return idx;
        }

        protected override void OnMouseMove(MouseEventArgs e)
        {
            int idx = IndexAt(e.X);
            if (idx != hoveredIndex) { hoveredIndex = idx; Invalidate(); }
            base.OnMouseMove(e);
        }

        protected override void OnMouseLeave(EventArgs e)
        {
            if (hoveredIndex != -1) { hoveredIndex = -1; Invalidate(); }
            base.OnMouseLeave(e);
        }

        protected override void OnMouseDown(MouseEventArgs e)
        {
            if (e.Button == MouseButtons.Left)
            {
                Focus();
                int idx = IndexAt(e.X);
                if (idx >= 0 && idx != selectedIndex)
                {
                    selectedIndex = idx;
                    Invalidate();
                    if (SelectedIndexChanged != null) SelectedIndexChanged(this, EventArgs.Empty);
                }
            }
            base.OnMouseDown(e);
        }

        protected override void OnGotFocus(EventArgs e) { Invalidate(); base.OnGotFocus(e); }
        protected override void OnLostFocus(EventArgs e) { Invalidate(); base.OnLostFocus(e); }

        protected override bool IsInputKey(Keys keyData)
        {
            if (keyData == Keys.Left || keyData == Keys.Right) return true;
            return base.IsInputKey(keyData);
        }

        protected override void OnKeyDown(KeyEventArgs e)
        {
            if (items.Length > 0 && (e.KeyCode == Keys.Left || e.KeyCode == Keys.Right))
            {
                int dir = e.KeyCode == Keys.Left ? -1 : 1;
                selectedIndex = (selectedIndex + dir + items.Length) % items.Length;
                Invalidate();
                if (SelectedIndexChanged != null) SelectedIndexChanged(this, EventArgs.Empty);
                e.Handled = true;
            }
            base.OnKeyDown(e);
        }

        protected override void OnPaintBackground(PaintEventArgs e)
        {
            Color bg = Parent != null ? Parent.BackColor : Theme.Panel;
            using (SolidBrush b = new SolidBrush(bg))
                e.Graphics.FillRectangle(b, ClientRectangle);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            Rectangle outer = new Rectangle(0, 0, Width - 1, Height - 1);
            int r = Scaling.Px(6);

            using (SolidBrush bg = new SolidBrush(Theme.Back))
                Draw.FillRoundRect(g, bg, outer, r);
            using (Pen border = new Pen(Focused ? Theme.FocusRing : Theme.Border, Focused ? 1.5f : 1f))
                Draw.DrawRoundRect(g, border, outer, r);

            if (items.Length == 0) return;
            int pad = Scaling.Px(3);
            int innerW = Width - pad * 2;
            for (int i = 0; i < items.Length; i++)
            {
                int x1 = pad + (i * innerW) / items.Length;
                int x2 = pad + ((i + 1) * innerW) / items.Length;
                Rectangle seg = new Rectangle(x1, pad, Math.Max(10, x2 - x1), Height - pad * 2);

                if (i == selectedIndex)
                {
                    using (SolidBrush sb = new SolidBrush(Theme.SurfaceActive))
                        Draw.FillRoundRect(g, sb, seg, Scaling.Px(4));
                    using (Pen sp = new Pen(Color.FromArgb(130, Theme.Accent), 1f))
                        Draw.DrawRoundRect(g, sp, seg, Scaling.Px(4));
                }
                else if (i == hoveredIndex)
                {
                    using (SolidBrush sb = new SolidBrush(Theme.Surface))
                        Draw.FillRoundRect(g, sb, seg, Scaling.Px(4));
                }

                Color tc = i == selectedIndex ? Theme.Text : i == hoveredIndex ? Theme.Text : Theme.Dim;
                Font tf = i == selectedIndex ? Theme.SmallBold : Theme.Small;
                TextRenderer.DrawText(g, items[i], tf, seg, tc,
                    TextFormatFlags.HorizontalCenter | TextFormatFlags.VerticalCenter | TextFormatFlags.EndEllipsis | TextFormatFlags.NoPrefix);
            }
        }
    }

    // One-click hardware profile card on Home screen.
    class ProfileTile : Control
    {
        string profileId;
        string title;
        string subtitle;
        bool active;
        bool hovered;

        public ProfileTile(string id, string title, string subtitle)
        {
            this.profileId = id;
            this.title = title;
            this.subtitle = subtitle;
            SetStyle(ControlStyles.AllPaintingInWmPaint | ControlStyles.UserPaint |
                ControlStyles.OptimizedDoubleBuffer | ControlStyles.ResizeRedraw | ControlStyles.Selectable, true);
            Cursor = Cursors.Hand;
            TabStop = true;
            Size = new Size(Scaling.Px(186), Scaling.Px(82));
        }

        public string ProfileId { get { return profileId; } }

        public string Subtitle
        {
            get { return subtitle; }
            set { subtitle = value ?? ""; Invalidate(); }
        }

        public bool Active
        {
            get { return active; }
            set { if (active != value) { active = value; Invalidate(); } }
        }

        protected override void OnMouseEnter(EventArgs e) { hovered = true; Invalidate(); base.OnMouseEnter(e); }
        protected override void OnMouseLeave(EventArgs e) { hovered = false; Invalidate(); base.OnMouseLeave(e); }
        protected override void OnGotFocus(EventArgs e) { Invalidate(); base.OnGotFocus(e); }
        protected override void OnLostFocus(EventArgs e) { Invalidate(); base.OnLostFocus(e); }

        protected override void OnMouseDown(MouseEventArgs e)
        {
            if (e.Button == MouseButtons.Left) Focus();
            base.OnMouseDown(e);
        }

        protected override void OnKeyDown(KeyEventArgs e)
        {
            if (e.KeyCode == Keys.Enter || e.KeyCode == Keys.Space)
            {
                OnClick(EventArgs.Empty);
                e.Handled = true;
            }
            base.OnKeyDown(e);
        }

        protected override void OnPaintBackground(PaintEventArgs e)
        {
            Color bg = Parent != null ? Parent.BackColor : Theme.Panel;
            using (SolidBrush b = new SolidBrush(bg))
                e.Graphics.FillRectangle(b, ClientRectangle);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            Rectangle rect = new Rectangle(0, 0, Width - 1, Height - 1);
            int r = Scaling.Px(7);

            Color fill = active ? Theme.SurfaceActive : hovered ? Theme.SurfaceHover : Theme.Surface;
            Color border = Focused ? Theme.FocusRing : active ? Theme.Accent : hovered ? Theme.BorderStrong : Theme.Border;
            float borderW = (Focused || active) ? 1.5f : 1f;

            using (SolidBrush sb = new SolidBrush(fill))
                Draw.FillRoundRect(g, sb, rect, r);
            using (Pen pb = new Pen(border, borderW))
                Draw.DrawRoundRect(g, pb, rect, r);

            int pad = Scaling.Px(12);
            Rectangle titleRect = new Rectangle(pad, Scaling.Px(10), Width - pad * 2, Scaling.Px(20));
            TextRenderer.DrawText(g, title, Theme.BodyBold, titleRect, active ? Theme.Accent : Theme.Text,
                TextFormatFlags.VerticalCenter | TextFormatFlags.EndEllipsis | TextFormatFlags.NoPrefix);

            Rectangle subRect = new Rectangle(pad, Scaling.Px(33), Width - pad * 2, Height - Scaling.Px(40));
            TextRenderer.DrawText(g, subtitle, Theme.Small, subRect, Theme.Dim,
                TextFormatFlags.WordBreak | TextFormatFlags.EndEllipsis | TextFormatFlags.NoPrefix);
        }
    }

    // Crisp horizontal meter bar for real memory / commit status (never synthetic).
    class MeterBar : Control
    {
        float ratio = 0f;
        Color barColor = Theme.Good;

        public MeterBar()
        {
            SetStyle(ControlStyles.AllPaintingInWmPaint | ControlStyles.UserPaint |
                ControlStyles.OptimizedDoubleBuffer | ControlStyles.ResizeRedraw, true);
            Size = new Size(Scaling.Px(160), Scaling.Px(6));
        }

        public void SetValue(float ratio, Color color)
        {
            this.ratio = Math.Max(0f, Math.Min(1f, ratio));
            this.barColor = color;
            Invalidate();
        }

        protected override void OnPaintBackground(PaintEventArgs e)
        {
            Color bg = Parent != null ? Parent.BackColor : Theme.Panel;
            using (SolidBrush b = new SolidBrush(bg))
                e.Graphics.FillRectangle(b, ClientRectangle);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            Rectangle track = new Rectangle(0, 0, Width - 1, Height - 1);
            int r = Math.Max(2, Height / 2);
            using (SolidBrush tb = new SolidBrush(Theme.Back))
                Draw.FillRoundRect(g, tb, track, r);
            int fillW = Math.Max(Height, (int)Math.Round(Width * ratio));
            if (ratio > 0.01f)
            {
                Rectangle fill = new Rectangle(0, 0, Math.Min(Width - 1, fillW), Height - 1);
                using (SolidBrush fb = new SolidBrush(barColor))
                    Draw.FillRoundRect(g, fb, fill, r);
            }
        }
    }

    // Dark-themed ContextMenuStrip renderer for 1-click option dropdown selection.
    class DarkMenuColorTable : ProfessionalColorTable
    {
        public override Color MenuBorder { get { return Theme.BorderStrong; } }
        public override Color MenuItemBorder { get { return Theme.Accent; } }
        public override Color MenuItemSelected { get { return Theme.SurfaceActive; } }
        public override Color ToolStripDropDownBackground { get { return Theme.Panel; } }
        public override Color ImageMarginGradientBegin { get { return Theme.Panel; } }
        public override Color ImageMarginGradientMiddle { get { return Theme.Panel; } }
        public override Color ImageMarginGradientEnd { get { return Theme.Panel; } }
    }

    class OptionDef
    {
        public string Key;
        public string Category;
        public string Label;
        public string EnvName;
        public string Description;
        public string VendorTag; // "", "NVIDIA", "DualSense"
        public string[] Values;
        public string[] Labels;
        public string DefaultValue;

        public OptionDef(string key, string category, string label, string envName,
            string description, string[] values, string[] labels, string defaultValue, string vendorTag)
        {
            Key = key;
            Category = category;
            Label = label;
            EnvName = envName;
            Description = description;
            Values = values;
            Labels = labels;
            DefaultValue = defaultValue;
            VendorTag = vendorTag ?? "";
        }

        public int IndexOf(string value)
        {
            if (value != null)
            {
                for (int i = 0; i < Values.Length; i++)
                {
                    if (string.Equals(Values[i], value, StringComparison.OrdinalIgnoreCase))
                        return i;
                }
            }
            for (int i = 0; i < Values.Length; i++)
            {
                if (string.Equals(Values[i], DefaultValue, StringComparison.OrdinalIgnoreCase))
                    return i;
            }
            return 0;
        }
    }

    // Setting row with 1-click dropdown menu on the value box plus < / > and arrow stepping.
    class SettingRow : Control
    {
        readonly OptionDef option;
        int selectedIndex;
        bool inspected;
        bool hovered;
        bool dimmed;
        int hoverZone; // 0=none, 1=prev, 2=value, 3=next

        public event EventHandler SelectionChanged;
        public event EventHandler Inspected;

        public SettingRow(OptionDef option)
        {
            this.option = option;
            SetStyle(ControlStyles.AllPaintingInWmPaint | ControlStyles.UserPaint |
                ControlStyles.OptimizedDoubleBuffer | ControlStyles.ResizeRedraw | ControlStyles.Selectable, true);
            Cursor = Cursors.Hand;
            TabStop = true;
            Size = new Size(Scaling.Px(500), Scaling.Px(44));
        }

        public OptionDef Option { get { return option; } }

        public bool Dimmed
        {
            get { return dimmed; }
            set { if (dimmed != value) { dimmed = value; Invalidate(); } }
        }

        public int SelectedIndex
        {
            get { return selectedIndex; }
            set
            {
                int clamped = Math.Max(0, Math.Min(option.Values.Length - 1, value));
                if (clamped == selectedIndex) return;
                selectedIndex = clamped;
                Invalidate();
            }
        }

        public string SelectedValue { get { return option.Values[selectedIndex]; } }
        public string SelectedLabel { get { return option.Labels[selectedIndex]; } }

        public bool IsInspected
        {
            get { return inspected; }
            set { if (inspected != value) { inspected = value; Invalidate(); } }
        }

        Rectangle SelectorRect()
        {
            int w = Math.Min(Scaling.Px(228), Math.Max(Scaling.Px(160), Width * 45 / 100));
            int h = Scaling.Px(28);
            return new Rectangle(Width - w - Scaling.Px(10), (Height - h) / 2, w, h);
        }

        Rectangle PrevRect(Rectangle sel) { return new Rectangle(sel.X, sel.Y, Scaling.Px(26), sel.Height); }
        Rectangle NextRect(Rectangle sel) { return new Rectangle(sel.Right - Scaling.Px(26), sel.Y, Scaling.Px(26), sel.Height); }
        Rectangle ValueRect(Rectangle sel) { return new Rectangle(sel.X + Scaling.Px(26), sel.Y, Math.Max(20, sel.Width - Scaling.Px(52)), sel.Height); }

        void SetChoice(int next)
        {
            if (next < 0 || next >= option.Values.Length) return;
            if (next == selectedIndex) return;
            selectedIndex = next;
            Invalidate();
            if (SelectionChanged != null) SelectionChanged(this, EventArgs.Empty);
        }

        void Step(int delta)
        {
            int next = (selectedIndex + delta + option.Values.Length) % option.Values.Length;
            SetChoice(next);
        }

        void OpenValueMenu()
        {
            ContextMenuStrip menu = new ContextMenuStrip();
            menu.Renderer = new ToolStripProfessionalRenderer(new DarkMenuColorTable());
            menu.BackColor = Theme.Panel;
            menu.ForeColor = Theme.Text;
            menu.Font = Theme.Body;
            menu.ShowImageMargin = false;

            for (int i = 0; i < option.Labels.Length; i++)
            {
                int idx = i;
                string prefix = (idx == selectedIndex) ? "* " : "  ";
                ToolStripMenuItem item = new ToolStripMenuItem(prefix + option.Labels[idx]);
                item.ForeColor = (idx == selectedIndex) ? Theme.Accent : Theme.Text;
                item.BackColor = Theme.Panel;
                item.Click += delegate { SetChoice(idx); };
                menu.Items.Add(item);
            }
            Rectangle sel = SelectorRect();
            menu.Show(this, new Point(sel.X, sel.Bottom + 2));
        }

        protected override void OnMouseEnter(EventArgs e) { hovered = true; Invalidate(); base.OnMouseEnter(e); }
        protected override void OnMouseLeave(EventArgs e) { hovered = false; hoverZone = 0; Invalidate(); base.OnMouseLeave(e); }

        protected override void OnMouseMove(MouseEventArgs e)
        {
            Rectangle sel = SelectorRect();
            int zone = 0;
            if (PrevRect(sel).Contains(e.Location)) zone = 1;
            else if (NextRect(sel).Contains(e.Location)) zone = 3;
            else if (ValueRect(sel).Contains(e.Location)) zone = 2;
            if (zone != hoverZone) { hoverZone = zone; Invalidate(); }
            base.OnMouseMove(e);
        }

        protected override void OnMouseDown(MouseEventArgs e)
        {
            if (e.Button == MouseButtons.Left)
            {
                Focus();
                if (Inspected != null) Inspected(this, EventArgs.Empty);
                Rectangle sel = SelectorRect();
                if (PrevRect(sel).Contains(e.Location)) Step(-1);
                else if (NextRect(sel).Contains(e.Location)) Step(1);
                else if (ValueRect(sel).Contains(e.Location)) OpenValueMenu();
            }
            else if (e.Button == MouseButtons.Right)
            {
                Focus();
                if (Inspected != null) Inspected(this, EventArgs.Empty);
                OpenValueMenu();
            }
            base.OnMouseDown(e);
        }

        protected override void OnGotFocus(EventArgs e)
        {
            if (Inspected != null) Inspected(this, EventArgs.Empty);
            Invalidate();
            base.OnGotFocus(e);
        }

        protected override void OnLostFocus(EventArgs e) { Invalidate(); base.OnLostFocus(e); }

        protected override bool IsInputKey(Keys keyData)
        {
            if (keyData == Keys.Left || keyData == Keys.Right) return true;
            return base.IsInputKey(keyData);
        }

        protected override void OnKeyDown(KeyEventArgs e)
        {
            if (e.KeyCode == Keys.Left) { Step(-1); e.Handled = true; }
            else if (e.KeyCode == Keys.Right) { Step(1); e.Handled = true; }
            else if (e.KeyCode == Keys.Enter || e.KeyCode == Keys.Space) { OpenValueMenu(); e.Handled = true; }
            base.OnKeyDown(e);
        }

        protected override void OnPaintBackground(PaintEventArgs e)
        {
            Color bg = Parent != null ? Parent.BackColor : Theme.Back;
            using (SolidBrush b = new SolidBrush(bg))
                e.Graphics.FillRectangle(b, ClientRectangle);
        }

        protected override void OnPaint(PaintEventArgs e)
        {
            Graphics g = e.Graphics;
            g.SmoothingMode = SmoothingMode.AntiAlias;
            Rectangle rect = new Rectangle(0, 0, Width - 1, Height - 1);
            int r = Scaling.Px(6);

            Color rowBg = inspected ? Theme.Surface : hovered ? Color.FromArgb(30, 30, 40) : Theme.Panel;
            Color rowBorder = Focused ? Theme.FocusRing : inspected ? Theme.BorderStrong : Theme.Border;
            float bw = Focused ? 1.5f : 1f;

            using (SolidBrush sb = new SolidBrush(rowBg))
                Draw.FillRoundRect(g, sb, rect, r);
            using (Pen pb = new Pen(rowBorder, bw))
                Draw.DrawRoundRect(g, pb, rect, r);

            Rectangle sel = SelectorRect();
            int labelRight = sel.X - Scaling.Px(10);

            // Optional vendor tag (NVIDIA / DualSense) drawn cleanly right of label
            if (option.VendorTag.Length > 0)
            {
                Size ts = TextRenderer.MeasureText(option.VendorTag, Theme.Kicker);
                int tw = ts.Width + Scaling.Px(8);
                int th = Scaling.Px(18);
                Rectangle tagRect = new Rectangle(labelRight - tw, (Height - th) / 2, tw, th);
                Color tagColor = dimmed ? Theme.Muted : Theme.Dim;
                using (SolidBrush tb = new SolidBrush(Theme.Back))
                    Draw.FillRoundRect(g, tb, tagRect, Scaling.Px(4));
                using (Pen tp = new Pen(Theme.Border, 1f))
                    Draw.DrawRoundRect(g, tp, tagRect, Scaling.Px(4));
                TextRenderer.DrawText(g, option.VendorTag, Theme.Kicker, tagRect, tagColor,
                    TextFormatFlags.HorizontalCenter | TextFormatFlags.VerticalCenter | TextFormatFlags.NoPrefix);
                labelRight = tagRect.X - Scaling.Px(8);
            }

            Rectangle labelRect = new Rectangle(Scaling.Px(12), 0, Math.Max(40, labelRight - Scaling.Px(12)), Height);
            Color labelColor = dimmed ? Theme.Muted : inspected ? Theme.Text : Theme.Dim;
            TextRenderer.DrawText(g, option.Label, inspected ? Theme.BodyBold : Theme.Body, labelRect, labelColor,
                TextFormatFlags.VerticalCenter | TextFormatFlags.EndEllipsis | TextFormatFlags.NoPrefix);

            // Selector control box
            using (SolidBrush sb = new SolidBrush(Theme.Back))
                Draw.FillRoundRect(g, sb, sel, Scaling.Px(5));
            using (Pen sp = new Pen(hoverZone == 2 ? Theme.BorderStrong : Theme.Border, 1f))
                Draw.DrawRoundRect(g, sp, sel, Scaling.Px(5));

            Rectangle prevR = PrevRect(sel);
            Rectangle nextR = NextRect(sel);
            Rectangle valR = ValueRect(sel);

            if (hoverZone == 1)
            {
                using (SolidBrush hb = new SolidBrush(Theme.SurfaceHover))
                    Draw.FillRoundRect(g, hb, Rectangle.Inflate(prevR, -1, -1), Scaling.Px(4));
            }
            if (hoverZone == 3)
            {
                using (SolidBrush hb = new SolidBrush(Theme.SurfaceHover))
                    Draw.FillRoundRect(g, hb, Rectangle.Inflate(nextR, -1, -1), Scaling.Px(4));
            }

            TextRenderer.DrawText(g, "<", Theme.BodyBold, prevR, hoverZone == 1 ? Theme.Text : Theme.Muted,
                TextFormatFlags.HorizontalCenter | TextFormatFlags.VerticalCenter | TextFormatFlags.NoPrefix);
            TextRenderer.DrawText(g, ">", Theme.BodyBold, nextR, hoverZone == 3 ? Theme.Text : Theme.Muted,
                TextFormatFlags.HorizontalCenter | TextFormatFlags.VerticalCenter | TextFormatFlags.NoPrefix);

            bool isDefault = string.Equals(SelectedValue, option.DefaultValue, StringComparison.OrdinalIgnoreCase);
            Color valColor = dimmed ? Theme.Muted : isDefault ? Theme.Dim : Theme.Accent;
            TextRenderer.DrawText(g, SelectedLabel, isDefault ? Theme.Small : Theme.SmallBold, valR, valColor,
                TextFormatFlags.HorizontalCenter | TextFormatFlags.VerticalCenter | TextFormatFlags.EndEllipsis | TextFormatFlags.NoPrefix);
        }
    }
}
