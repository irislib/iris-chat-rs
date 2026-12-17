using System;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Threading;
using System.Threading.Tasks;
using Windows.Graphics;
using Windows.Graphics.Capture;
using Windows.Graphics.DirectX;
using Windows.Graphics.DirectX.Direct3D11;
using Windows.Graphics.Imaging;
using Windows.Storage.Streams;

namespace IrisChat;

// OS-owned picker and capture indicator. Only the selected surface is read;
// screen audio is deliberately not captured (the call microphone is unchanged).
internal sealed class ScreenCapture : IDisposable
{
    internal enum FrameAction
    {
        Skip,
        Capture,
        Recreate,
    }

    private readonly GraphicsCaptureItem _item;
    private readonly IDirect3DDevice _device;
    private readonly Direct3D11CaptureFramePool _pool;
    private readonly GraphicsCaptureSession _session;
    private readonly Action<uint, uint, byte[]> _frame;
    private readonly Action _closed;
    private readonly object _lifecycle = new();
    private SizeInt32 _size;
    private bool _disposed;
    private bool _frameInFlight;
    private bool _resourcesDisposed;
    private long _lastFrame;
    public string Name => _item.DisplayName;

    internal static FrameAction DecideFrameAction(SizeInt32 currentSize, SizeInt32 frameSize, long now, long lastFrame, long frequency)
    {
        if (frameSize.Width <= 0 || frameSize.Height <= 0) return FrameAction.Skip;
        if (frameSize.Width != currentSize.Width || frameSize.Height != currentSize.Height) return FrameAction.Recreate;
        return now - lastFrame < frequency / 15 ? FrameAction.Skip : FrameAction.Capture;
    }

    internal static async Task<GraphicsCaptureItem?> PickAsync(IntPtr window)
    {
        if (!GraphicsCaptureSession.IsSupported()) throw new InvalidOperationException("Screen sharing is unavailable on this device.");
        var picker = new GraphicsCapturePicker();
        WinRT.Interop.InitializeWithWindow.Initialize(picker, window);
        return await picker.PickSingleItemAsync();
    }

    internal ScreenCapture(GraphicsCaptureItem item, Action<uint, uint, byte[]> frame, Action closed)
    {
        _item = item; _frame = frame; _closed = closed; _size = item.Size;
        _device = CreateDevice();
        Direct3D11CaptureFramePool? pool = null;
        GraphicsCaptureSession? session = null;
        try
        {
            pool = Direct3D11CaptureFramePool.CreateFreeThreaded(_device, DirectXPixelFormat.B8G8R8A8UIntNormalized, 2, _size);
            session = pool.CreateCaptureSession(item);
            pool.FrameArrived += OnFrame;
            _item.Closed += OnClosed;
            _pool = pool;
            _session = session;
        }
        catch
        {
            if (pool != null)
            {
                try { pool.FrameArrived -= OnFrame; } catch { }
            }
            try { _item.Closed -= OnClosed; } catch { }
            try { session?.Dispose(); } catch { }
            try { pool?.Dispose(); } catch { }
            try { _device.Dispose(); } catch { }
            throw;
        }
    }

    internal void Start() => _session.StartCapture();

    private bool IsDisposed
    {
        get { lock (_lifecycle) return _disposed; }
    }

    private void OnClosed(GraphicsCaptureItem sender, object args)
    {
        if (!IsDisposed) _closed();
    }

    private async void OnFrame(Direct3D11CaptureFramePool sender, object args)
    {
        lock (_lifecycle)
        {
            if (_disposed || _frameInFlight) return;
            _frameInFlight = true;
        }
        try
        {
            var size = _size;
            var recreate = false;
            using (var frame = sender.TryGetNextFrame())
            {
                if (frame == null) return;
                size = frame.ContentSize;
                var now = Stopwatch.GetTimestamp();
                var action = DecideFrameAction(_size, size, now, _lastFrame, Stopwatch.Frequency);
                if (action == FrameAction.Skip) return;
                if (action == FrameAction.Recreate)
                {
                    recreate = true;
                }
                else
                {
                    _lastFrame = now;
                    using var bitmap = await SoftwareBitmap.CreateCopyFromSurfaceAsync(frame.Surface, BitmapAlphaMode.Ignore);
                    if (IsDisposed) return;
                    var width = bitmap.PixelWidth; var height = bitmap.PixelHeight;
                    if (width > 8192 || height > 8192 || (long)width * height > 16_777_216) return;
                    var bytes = new byte[checked(width * height * 4)];
                    var buffer = new Windows.Storage.Streams.Buffer((uint)bytes.Length);
                    bitmap.CopyToBuffer(buffer);
                    using var reader = DataReader.FromBuffer(buffer);
                    reader.ReadBytes(bytes);
                    for (var i = 0; i < bytes.Length; i += 4) (bytes[i], bytes[i + 2]) = (bytes[i + 2], bytes[i]);
                    // Disposal waits for an in-flight submission. A frame from an
                    // old selection cannot arrive after a new selection starts.
                    lock (_lifecycle)
                        if (!_disposed) _frame((uint)width, (uint)height, bytes);
                }
            }
            if (recreate && !IsDisposed)
            {
                _size = size;
                sender.Recreate(_device, DirectXPixelFormat.B8G8R8A8UIntNormalized, 2, size);
            }
        }
        catch (Exception)
        {
            if (!IsDisposed) _closed();
        }
        finally
        {
            bool shouldDisposeResources;
            lock (_lifecycle)
            {
                _frameInFlight = false;
                shouldDisposeResources = _disposed && !_resourcesDisposed;
                if (shouldDisposeResources) _resourcesDisposed = true;
            }
            if (shouldDisposeResources) DisposeNativeResources();
        }
    }

    public void Dispose()
    {
        bool shouldDisposeResources;
        lock (_lifecycle)
        {
            if (_disposed) return;
            _disposed = true;
            shouldDisposeResources = !_frameInFlight && !_resourcesDisposed;
            if (shouldDisposeResources) _resourcesDisposed = true;
        }
        if (shouldDisposeResources) DisposeNativeResources();
    }

    private void DisposeNativeResources()
    {
        try { _item.Closed -= OnClosed; } catch { }
        try { _pool.FrameArrived -= OnFrame; } catch { }
        try { _session.Dispose(); } catch { }
        try { _pool.Dispose(); } catch { }
        try { _device.Dispose(); } catch { }
    }

    private static IDirect3DDevice CreateDevice()
    {
        IntPtr device = IntPtr.Zero, context = IntPtr.Zero, dxgi = IntPtr.Zero, inspectable = IntPtr.Zero;
        try
        {
            // D3D11_CREATE_DEVICE_BGRA_SUPPORT, hardware driver. No third-party graphics wrapper.
            Marshal.ThrowExceptionForHR(D3D11CreateDevice(IntPtr.Zero, 1, IntPtr.Zero, 0x20, IntPtr.Zero, 0, 7,
                out device, out _, out context));
            var iid = new Guid("54ec77fa-1377-44e6-8c32-88fd5f44c84c");
            Marshal.ThrowExceptionForHR(Marshal.QueryInterface(device, ref iid, out dxgi));
            Marshal.ThrowExceptionForHR(CreateDirect3D11DeviceFromDXGIDevice(dxgi, out inspectable));
            return WinRT.MarshalInterface<IDirect3DDevice>.FromAbi(inspectable);
        }
        finally
        {
            if (inspectable != IntPtr.Zero) Marshal.Release(inspectable);
            if (dxgi != IntPtr.Zero) Marshal.Release(dxgi);
            if (context != IntPtr.Zero) Marshal.Release(context);
            if (device != IntPtr.Zero) Marshal.Release(device);
        }
    }
    [DllImport("d3d11.dll", ExactSpelling = true)]
    private static extern int D3D11CreateDevice(IntPtr adapter, int driver, IntPtr software, uint flags,
        IntPtr levels, uint count, uint sdk, out IntPtr device, out int level, out IntPtr context);
    [DllImport("d3d11.dll", ExactSpelling = true)]
    private static extern int CreateDirect3D11DeviceFromDXGIDevice(IntPtr device, out IntPtr result);
}
