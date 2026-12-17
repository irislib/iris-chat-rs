package to.iris.chat.ui.screens

import android.Manifest
import android.content.pm.PackageManager
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.background
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.camera.core.CameraSelector
import androidx.camera.core.ExperimentalGetImage
import androidx.camera.core.ImageAnalysis
import androidx.camera.core.Preview
import androidx.camera.lifecycle.ProcessCameraProvider
import androidx.camera.view.PreviewView
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.statusBarsPadding
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.rounded.Close
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Path
import androidx.compose.ui.graphics.PathEffect
import androidx.compose.ui.graphics.drawscope.Stroke
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.core.content.ContextCompat
import androidx.lifecycle.compose.LocalLifecycleOwner
import com.google.mlkit.vision.barcode.BarcodeScannerOptions
import com.google.mlkit.vision.barcode.BarcodeScanning
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.common.InputImage
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import to.iris.chat.ui.components.IrisTextButton

internal object QrScannerTestOverrides {
    @Volatile
    var nextScannedValue: String? = null

    fun consume(): String? {
        val value = nextScannedValue
        nextScannedValue = null
        return value
    }
}

@androidx.annotation.OptIn(ExperimentalGetImage::class)
@Composable
fun QrScannerDialog(
    onDismiss: () -> Unit,
    onScanned: (String) -> String?,
) {
    QrScannerHost(
        onDismiss = onDismiss,
        onScanned = onScanned,
    ) { previewView, error ->
        Dialog(
            onDismissRequest = onDismiss,
            properties = DialogProperties(usePlatformDefaultWidth = false),
        ) {
            QrScannerCamera(
                previewView = previewView,
                error = error,
                onDismiss = onDismiss,
                showHeader = true,
                modifier = Modifier.fillMaxSize(),
            )
        }
    }
}

@androidx.annotation.OptIn(ExperimentalGetImage::class)
@Composable
internal fun QrScannerPane(
    onDismiss: () -> Unit,
    onScanned: (String) -> String?,
    modifier: Modifier = Modifier,
) {
    QrScannerHost(
        onDismiss = onDismiss,
        onScanned = onScanned,
    ) { previewView, error ->
        QrScannerCamera(
            previewView = previewView,
            error = error,
            onDismiss = onDismiss,
            showHeader = false,
            modifier = modifier,
        )
    }
}

@androidx.annotation.OptIn(ExperimentalGetImage::class)
@Composable
private fun QrScannerHost(
    onDismiss: () -> Unit,
    onScanned: (String) -> String?,
    content: @Composable (PreviewView, String?) -> Unit,
) {
    val injectedScan = remember { QrScannerTestOverrides.consume() }
    LaunchedEffect(injectedScan) {
        if (!injectedScan.isNullOrBlank()) {
            onScanned(injectedScan.trim())
        }
    }
    if (!injectedScan.isNullOrBlank()) {
        return
    }

    val context = LocalContext.current
    val lifecycleOwner = LocalLifecycleOwner.current
    var error by remember { mutableStateOf<String?>(null) }
    var hasPermission by remember {
        mutableStateOf(
            ContextCompat.checkSelfPermission(context, Manifest.permission.CAMERA) ==
                PackageManager.PERMISSION_GRANTED,
        )
    }

    val permissionLauncher =
        rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
            hasPermission = granted
            if (!granted) {
                error = "Camera permission is required to scan codes."
            }
        }

    LaunchedEffect(Unit) {
        if (!hasPermission) {
            permissionLauncher.launch(Manifest.permission.CAMERA)
        }
    }

    if (!hasPermission) {
        AlertDialog(
            onDismissRequest = onDismiss,
            title = { Text("Scan code") },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        text = error ?: "Waiting for camera permission…",
                        color = MaterialTheme.colorScheme.error,
                    )
                    Text(
                        text = "You can still paste a user ID manually.",
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            },
            confirmButton = {
                IrisTextButton(onClick = { permissionLauncher.launch(Manifest.permission.CAMERA) }) {
                    Text("Retry")
                }
            },
            dismissButton = {
                IrisTextButton(onClick = onDismiss) {
                    Text("Close")
                }
            },
        )
        return
    }

    val previewView =
        remember {
            PreviewView(context).apply {
                scaleType = PreviewView.ScaleType.FILL_CENTER
            }
        }
    val scanner =
        remember {
            val options =
                BarcodeScannerOptions.Builder()
                    .setBarcodeFormats(Barcode.FORMAT_QR_CODE)
                    .build()
            BarcodeScanning.getClient(options)
        }
    val analysisExecutor = remember { Executors.newSingleThreadExecutor() }
    val didEmit = remember { AtomicBoolean(false) }
    val inFlight = remember { AtomicBoolean(false) }
    val disposed = remember { AtomicBoolean(false) }
    val latestOnScanned by rememberUpdatedState(onScanned)
    var cameraProvider: ProcessCameraProvider? by remember { mutableStateOf(null) }

    DisposableEffect(Unit) {
        onDispose {
            disposed.set(true)
            runCatching { cameraProvider?.unbindAll() }
            runCatching { scanner.close() }
            runCatching { analysisExecutor.shutdown() }
        }
    }

    LaunchedEffect(Unit) {
        try {
            val future = ProcessCameraProvider.getInstance(context)
            future.addListener(
                {
                    try {
                        val provider = future.get()
                        if (disposed.get()) {
                            runCatching { provider.unbindAll() }
                            return@addListener
                        }
                        cameraProvider = provider
                    } catch (_: Exception) {
                        if (!disposed.get()) {
                            error = "Camera isn’t available right now."
                        }
                    }
                },
                ContextCompat.getMainExecutor(context),
            )
        } catch (_: Exception) {
            if (!disposed.get()) {
                error = "Camera isn’t available right now."
            }
        }
    }

    LaunchedEffect(cameraProvider) {
        val provider = cameraProvider ?: return@LaunchedEffect
        if (disposed.get()) return@LaunchedEffect
        error = null
        didEmit.set(false)
        inFlight.set(false)

        val preview = Preview.Builder().build()
        preview.setSurfaceProvider(previewView.surfaceProvider)

        val analysis =
            ImageAnalysis.Builder()
                .setBackpressureStrategy(ImageAnalysis.STRATEGY_KEEP_ONLY_LATEST)
                .build()

        analysis.setAnalyzer(analysisExecutor) { imageProxy ->
            if (disposed.get()) {
                imageProxy.close()
                return@setAnalyzer
            }
            val mediaImage = imageProxy.image
            if (mediaImage == null) {
                imageProxy.close()
                return@setAnalyzer
            }
            if (!inFlight.compareAndSet(false, true)) {
                imageProxy.close()
                return@setAnalyzer
            }

            try {
                val image = InputImage.fromMediaImage(mediaImage, imageProxy.imageInfo.rotationDegrees)
                scanner.process(image)
                    .addOnSuccessListener { barcodes ->
                        if (disposed.get()) {
                            return@addOnSuccessListener
                        }
                        val raw = barcodes.firstOrNull()?.rawValue?.trim().orEmpty()
                        if (raw.isBlank()) {
                            return@addOnSuccessListener
                        }
                        if (!didEmit.compareAndSet(false, true)) {
                            return@addOnSuccessListener
                        }

                        val errorMessage = latestOnScanned(raw)
                        if (errorMessage != null && !disposed.get()) {
                            didEmit.set(false)
                            error = errorMessage
                        }
                    }.addOnFailureListener {
                        // Keep scanning unless the user dismisses.
                    }.addOnCompleteListener {
                        inFlight.set(false)
                        imageProxy.close()
                    }
            } catch (_: Exception) {
                inFlight.set(false)
                imageProxy.close()
            }
        }

        val bound =
            bindFirstWorkingCamera(
                candidates = listOf(CameraSelector.DEFAULT_BACK_CAMERA, CameraSelector.DEFAULT_FRONT_CAMERA),
                isAvailable = { selector -> provider.hasCamera(selector) },
                bind = { selector ->
                    runCatching { provider.unbindAll() }
                    provider.bindToLifecycle(lifecycleOwner, selector, preview, analysis)
                },
            )
        if (bound == null && !disposed.get()) {
            error = "Camera isn’t available right now."
        }
    }

    content(previewView, error)
}

@Composable
private fun QrScannerCamera(
    previewView: PreviewView,
    error: String?,
    onDismiss: () -> Unit,
    showHeader: Boolean,
    modifier: Modifier = Modifier,
) {
    Box(
        modifier =
            modifier
                .background(Color.Black),
    ) {
        AndroidView(
            factory = { previewView },
            modifier = Modifier.fillMaxSize(),
        )
        QrScannerCrosshair(modifier = Modifier.fillMaxSize())
        if (showHeader) {
            Row(
                modifier =
                    Modifier
                        .fillMaxWidth()
                        .statusBarsPadding()
                        .padding(horizontal = 4.dp, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                IconButton(onClick = onDismiss) {
                    Icon(
                        imageVector = Icons.Rounded.Close,
                        contentDescription = "Close scanner",
                        tint = Color.White,
                    )
                }
                Text(
                    text = "Scan code",
                    style = MaterialTheme.typography.titleLarge,
                    color = Color.White,
                )
            }
        }
        error?.let { message ->
            Text(
                text = message,
                modifier =
                    Modifier
                        .align(Alignment.BottomCenter)
                        .navigationBarsPadding()
                        .padding(horizontal = 24.dp, vertical = 28.dp)
                        .background(Color.Black.copy(alpha = 0.62f), RoundedCornerShape(18.dp))
                        .padding(horizontal = 14.dp, vertical = 10.dp),
                style = MaterialTheme.typography.bodyMedium,
                color = Color.White,
            )
        }
    }
}

@Composable
private fun QrScannerCrosshair(modifier: Modifier = Modifier) {
    val path = remember { Path() }
    Canvas(modifier = modifier) {
        val crosshairWidth = size.minDimension * 0.6f
        val lineLength = crosshairWidth * 0.125f
        val topLeft = center - Offset(crosshairWidth / 2f, crosshairWidth / 2f)
        val topRight = center + Offset(crosshairWidth / 2f, -crosshairWidth / 2f)
        val bottomRight = center + Offset(crosshairWidth / 2f, crosshairWidth / 2f)
        val bottomLeft = center + Offset(-crosshairWidth / 2f, crosshairWidth / 2f)
        path.reset()
        path.moveTo(topLeft.x, topLeft.y + lineLength)
        path.lineTo(topLeft.x, topLeft.y)
        path.lineTo(topLeft.x + lineLength, topLeft.y)
        path.moveTo(topRight.x - lineLength, topRight.y)
        path.lineTo(topRight.x, topRight.y)
        path.lineTo(topRight.x, topRight.y + lineLength)
        path.moveTo(bottomRight.x, bottomRight.y - lineLength)
        path.lineTo(bottomRight.x, bottomRight.y)
        path.lineTo(bottomRight.x - lineLength, bottomRight.y)
        path.moveTo(bottomLeft.x + lineLength, bottomLeft.y)
        path.lineTo(bottomLeft.x, bottomLeft.y)
        path.lineTo(bottomLeft.x, bottomLeft.y - lineLength)
        drawPath(
            path = path,
            color = Color.White,
            style =
                Stroke(
                    width = 3.dp.toPx(),
                    pathEffect = PathEffect.cornerPathEffect(10.dp.toPx()),
                ),
        )
    }
}

internal fun <T> bindFirstWorkingCamera(
    candidates: List<T>,
    isAvailable: (T) -> Boolean,
    bind: (T) -> Unit,
): T? {
    for (candidate in candidates) {
        val available = runCatching { isAvailable(candidate) }.getOrDefault(false)
        if (!available) continue
        if (runCatching { bind(candidate) }.isSuccess) {
            return candidate
        }
    }
    return null
}
