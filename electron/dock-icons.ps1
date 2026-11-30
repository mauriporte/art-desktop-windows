# Saves each shortcut's icon as a 128 px PNG, the way Explorer draws it (IShellItemImageFactory, icon only, no
# shortcut arrow). Works for shortcuts with no file target too (File Explorer, Control Panel...).
param([Parameter(Mandatory)][string]$OutDir, [Parameter(Mandatory, ValueFromRemainingArguments)][string[]]$Links)
$ErrorActionPreference = 'Stop'
Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System; using System.Drawing; using System.Runtime.InteropServices;
public static class ShellIcon {
  [ComImport, Guid("bcc18b79-ba16-442f-80c4-8a59c30c463b"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
  interface IShellItemImageFactory { void GetImage(SIZE size, int flags, out IntPtr phbm); }
  [StructLayout(LayoutKind.Sequential)] struct SIZE { public int cx, cy; public SIZE(int x, int y) { cx = x; cy = y; } }
  [DllImport("shell32.dll", CharSet = CharSet.Unicode, PreserveSig = false)]
  static extern void SHCreateItemFromParsingName(string path, IntPtr pbc, ref Guid riid, out IShellItemImageFactory ppv);
  [DllImport("gdi32.dll")] static extern bool DeleteObject(IntPtr h);
  [StructLayout(LayoutKind.Sequential)] struct BITMAP { public int bmType, bmWidth, bmHeight, bmWidthBytes; public ushort bmPlanes, bmBitsPixel; public IntPtr bmBits; }
  [DllImport("gdi32.dll")] static extern int GetObject(IntPtr h, int size, out BITMAP bm);
  [StructLayout(LayoutKind.Sequential)] struct BMIH { public int biSize, biWidth, biHeight; public short biPlanes, biBitCount; public int biCompression, biSizeImage, biXPelsPerMeter, biYPelsPerMeter, biClrUsed, biClrImportant; }
  [StructLayout(LayoutKind.Sequential)] struct DIBSECTION { public BITMAP dsBm; public BMIH dsBmih; public int f0, f1, f2; public IntPtr dshSection; public int dsOffset; }
  [DllImport("gdi32.dll")] static extern int GetObject(IntPtr h, int size, out DIBSECTION ds);
  // a DIB section says its own row order (biHeight > 0: bottom row first); a picture read the wrong way is upside down
  static Bitmap View(DIBSECTION ds) {
    var bm = ds.dsBm; var fmt = System.Drawing.Imaging.PixelFormat.Format32bppPArgb;
    return ds.dsBmih.biHeight > 0 ? new Bitmap(bm.bmWidth, bm.bmHeight, -bm.bmWidthBytes, fmt, bm.bmBits + bm.bmWidthBytes * (bm.bmHeight - 1))
      : new Bitmap(bm.bmWidth, bm.bmHeight, bm.bmWidthBytes, fmt, bm.bmBits);
  }
  public static void Save(string path, string png, int px) {
    Guid iid = typeof(IShellItemImageFactory).GUID; IShellItemImageFactory f;
    SHCreateItemFromParsingName(path, IntPtr.Zero, ref iid, out f);
    IntPtr hbm; f.GetImage(new SIZE(px, px), 0x4 /* SIIGBF_ICONONLY */, out hbm);
    try {
      // the shell hands back a 32-bit premultiplied DIB section: wrap its pixels directly to keep the alpha channel
      DIBSECTION ds; GetObject(hbm, Marshal.SizeOf(typeof(DIBSECTION)), out ds); var bm = ds.dsBm;
      if (bm.bmBitsPixel != 32 || bm.bmBits == IntPtr.Zero) { using (var b = Image.FromHbitmap(hbm)) b.Save(png, System.Drawing.Imaging.ImageFormat.Png); return; }
      using (var view = View(ds))
      using (var copy = new Bitmap(view)) copy.Save(png, System.Drawing.Imaging.ImageFormat.Png);
    } finally { DeleteObject(hbm); }
  }
}
'@
New-Item -ItemType Directory -Force $OutDir | Out-Null
foreach ($l in $Links) {
  try { [ShellIcon]::Save($l, (Join-Path $OutDir ([IO.Path]::GetFileNameWithoutExtension($l) + '.png')), 128) }
  catch { Write-Error "$l : $_" -ErrorAction Continue }
}
