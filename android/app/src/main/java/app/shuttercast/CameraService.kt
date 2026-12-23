package app.shuttercast

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.Service
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.graphics.Rect
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCaptureSession
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraDevice
import android.hardware.camera2.CameraManager
import android.hardware.camera2.CaptureRequest
import android.hardware.camera2.params.OutputConfiguration
import android.hardware.camera2.params.SessionConfiguration
import android.hardware.display.DisplayManager
import android.media.MediaCodec
import android.media.MediaCodecInfo
import android.media.MediaCodecList
import android.media.MediaFormat
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.HandlerThread
import android.os.IBinder
import android.util.Log
import android.util.Range
import android.util.Size
import android.view.Display
import android.view.Surface
import java.util.concurrent.Executor
import java.util.concurrent.atomic.AtomicLong
import kotlin.math.abs
import kotlin.math.roundToInt

class CameraService : Service() {
    companion object {
        private const val TAG = "Shuttercast"
        private const val CHANNEL_ID = "shuttercast"
        private const val NOTIFICATION_ID = 1

        @Volatile
        var instance: CameraService? = null
            private set
    }

    private data class Config(
        val width: Int,
        val height: Int,
        val fps: Int,
        val bitrateKbps: Int,
        val cameraId: String,
    )

    private val generation = AtomicLong()

    @Volatile private var thread: HandlerThread? = null
    @Volatile private var handler: Handler? = null
    @Volatile private var camera: CameraDevice? = null
    @Volatile private var session: CameraCaptureSession? = null
    @Volatile private var encoder: MediaCodec? = null
    @Volatile private var surface: Surface? = null
    @Volatile private var requestBuilder: CaptureRequest.Builder? = null
    @Volatile private var characteristics: CameraCharacteristics? = null
    @Volatile private var sensorOrientation = 0
    @Volatile private var lensFacing = CameraCharacteristics.LENS_FACING_BACK
    @Volatile private var userRotation = 0
    @Volatile private var userMirror = false
    @Volatile private var torch = false
    @Volatile private var zoom = 1f

    override fun onCreate() {
        super.onCreate()
        instance = this
        val manager = getSystemService(NotificationManager::class.java)
        manager.createNotificationChannel(
            NotificationChannel(CHANNEL_ID, "Streaming", NotificationManager.IMPORTANCE_LOW),
        )
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (checkSelfPermission(Manifest.permission.CAMERA) != PackageManager.PERMISSION_GRANTED) {
            Log.e(TAG, "the camera permission is missing")
            stopSelf()
            return START_NOT_STICKY
        }
        val notification = Notification.Builder(this, CHANNEL_ID)
            .setContentTitle("Shuttercast")
            .setContentText("Streaming to your computer")
            .setSmallIcon(android.R.drawable.ic_menu_camera)
            .build()
        try {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
                startForeground(NOTIFICATION_ID, notification, ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA)
            } else {
                startForeground(NOTIFICATION_ID, notification)
            }
        } catch (error: SecurityException) {
            Log.e(TAG, "cannot run in the foreground", error)
            stopSelf()
            return START_NOT_STICKY
        }
        val config = Config(
            intent?.getIntExtra("width", 1280) ?: 1280,
            intent?.getIntExtra("height", 720) ?: 720,
            intent?.getIntExtra("fps", 30) ?: 30,
            intent?.getIntExtra("bitrate", 4000) ?: 4000,
            intent?.getStringExtra("camera") ?: "0",
        )
        if (!start(config)) {
            stopSelf()
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        stop()
        instance = null
        super.onDestroy()
    }

    @Synchronized
    private fun start(config: Config): Boolean {
        stop()
        val manager = getSystemService(CameraManager::class.java)
        val id = if (manager.cameraIdList.contains(config.cameraId)) {
            config.cameraId
        } else {
            manager.cameraIdList.firstOrNull()
        }
        if (id == null) {
            Log.e(TAG, "no camera is available")
            return false
        }
        val properties = runCatching { manager.getCameraCharacteristics(id) }.getOrElse {
            Log.e(TAG, "cannot read camera $id", it)
            return false
        }
        val size = outputSize(properties, config.width, config.height)
        val codec = runCatching { createEncoder(size, config) }.getOrElse {
            Log.e(TAG, "cannot create the encoder", it)
            return false
        }
        val inputSurface = runCatching { codec.createInputSurface() }.getOrElse {
            Log.e(TAG, "cannot create the encoder surface", it)
            codec.release()
            return false
        }
        val worker = HandlerThread("shuttercast-camera").apply { start() }
        val workerHandler = Handler(worker.looper)
        val mine = generation.get()
        characteristics = properties
        sensorOrientation = properties.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 0
        lensFacing = properties.get(CameraCharacteristics.LENS_FACING)
            ?: CameraCharacteristics.LENS_FACING_BACK
        thread = worker
        handler = workerHandler
        encoder = codec
        surface = inputSurface
        codec.setCallback(object : MediaCodec.Callback() {
            override fun onInputBufferAvailable(codec: MediaCodec, index: Int) = Unit

            override fun onOutputBufferAvailable(codec: MediaCodec, index: Int, info: MediaCodec.BufferInfo) {
                val buffer = codec.getOutputBuffer(index)
                try {
                    if (generation.get() != mine || buffer == null) {
                        return
                    }
                    if (info.size <= 0 || info.offset < 0 || info.offset + info.size > buffer.capacity()) {
                        return
                    }
                    buffer.position(info.offset)
                    if ((info.flags and MediaCodec.BUFFER_FLAG_CODEC_CONFIG) != 0) {
                        val data = ByteArray(info.size)
                        buffer.get(data)
                        Native.setCodecConfig(data)
                    } else {
                        Native.pushVideo(
                            buffer,
                            info.size,
                            info.presentationTimeUs,
                            (info.flags and MediaCodec.BUFFER_FLAG_KEY_FRAME) != 0,
                            rotationDegrees(),
                            userMirror,
                        )
                    }
                } catch (error: Exception) {
                    Log.e(TAG, "cannot hand a frame to the sender", error)
                } finally {
                    codec.releaseOutputBuffer(index, false)
                }
            }

            override fun onOutputFormatChanged(codec: MediaCodec, format: MediaFormat) {
                if (generation.get() != mine) {
                    return
                }
                val config = format.getByteBuffer("csd-0") ?: return
                val data = ByteArray(config.remaining())
                config.get(data)
                Native.setCodecConfig(data)
            }

            override fun onError(codec: MediaCodec, error: MediaCodec.CodecException) {
                Log.e(TAG, "the encoder failed", error)
            }
        }, workerHandler)
        codec.start()
        workerHandler.post {
            if (generation.get() != mine) {
                return@post
            }
            try {
                manager.openCamera(id, object : CameraDevice.StateCallback() {
                    override fun onOpened(device: CameraDevice) {
                        if (generation.get() != mine) {
                            device.close()
                            return
                        }
                        camera = device
                        openSession(device, inputSurface, config.fps, workerHandler, mine)
                    }

                    override fun onDisconnected(device: CameraDevice) {
                        device.close()
                        fail(mine)
                    }

                    override fun onError(device: CameraDevice, error: Int) {
                        Log.e(TAG, "camera error $error")
                        device.close()
                        fail(mine)
                    }
                }, workerHandler)
            } catch (error: SecurityException) {
                Log.e(TAG, "the camera permission is missing", error)
                fail(mine)
            }
        }
        return true
    }

    private fun fail(mine: Long) {
        if (generation.get() != mine) {
            return
        }
        stop()
        stopSelf()
    }

    private fun openSession(device: CameraDevice, surface: Surface, fps: Int, handler: Handler, mine: Long) {
        val executor = Executor { task -> handler.post(task) }
        val configuration = SessionConfiguration(
            SessionConfiguration.SESSION_REGULAR,
            listOf(OutputConfiguration(surface)),
            executor,
            object : CameraCaptureSession.StateCallback() {
                override fun onConfigured(captureSession: CameraCaptureSession) {
                    if (generation.get() != mine) {
                        captureSession.close()
                        return
                    }
                    session = captureSession
                    val builder = device.createCaptureRequest(CameraDevice.TEMPLATE_RECORD)
                    builder.addTarget(surface)
                    builder.set(
                        CaptureRequest.CONTROL_AF_MODE,
                        CaptureRequest.CONTROL_AF_MODE_CONTINUOUS_VIDEO,
                    )
                    builder.set(CaptureRequest.CONTROL_AE_TARGET_FPS_RANGE, frameRateRange(fps))
                    requestBuilder = builder
                    applyControls(builder)
                    try {
                        captureSession.setRepeatingRequest(builder.build(), null, handler)
                    } catch (error: Exception) {
                        Log.e(TAG, "cannot start the capture", error)
                        fail(mine)
                    }
                }

                override fun onConfigureFailed(captureSession: CameraCaptureSession) {
                    Log.e(TAG, "the capture session could not be configured")
                    captureSession.close()
                    fail(mine)
                }
            },
        )
        device.createCaptureSession(configuration)
    }

    private fun applyControls(builder: CaptureRequest.Builder) {
        builder.set(
            CaptureRequest.FLASH_MODE,
            if (torch) CaptureRequest.FLASH_MODE_TORCH else CaptureRequest.FLASH_MODE_OFF,
        )
        val properties = characteristics ?: return
        if (zoom <= 1f) {
            return
        }
        val active = properties.get(CameraCharacteristics.SENSOR_INFO_ACTIVE_ARRAY_SIZE) ?: return
        val maxZoom = properties.get(CameraCharacteristics.SCALER_AVAILABLE_MAX_DIGITAL_ZOOM) ?: 1f
        val factor = zoom.coerceIn(1f, maxZoom)
        val width = (active.width() / factor).roundToInt()
        val height = (active.height() / factor).roundToInt()
        val left = (active.width() - width) / 2
        val top = (active.height() - height) / 2
        builder.set(CaptureRequest.SCALER_CROP_REGION, Rect(left, top, left + width, top + height))
    }

    private fun frameRateRange(fps: Int): Range<Int> {
        val ranges = characteristics
            ?.get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
            ?: return Range(fps, fps)
        return ranges.firstOrNull { it.lower <= fps && it.upper >= fps }
            ?: ranges.maxByOrNull { it.upper }
            ?: Range(fps, fps)
    }

    private fun outputSize(properties: CameraCharacteristics, width: Int, height: Int): Size {
        val sizes = properties
            .get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
            ?.getOutputSizes(SurfaceTexture::class.java)
            ?: return Size(width, height)
        return sizes.firstOrNull { it.width == width && it.height == height }
            ?: sizes.filter { it.width <= width && it.height <= height }
                .maxByOrNull { it.width.toLong() * it.height }
            ?: sizes.minByOrNull { abs(it.width.toLong() * it.height - width.toLong() * height) }
            ?: Size(width, height)
    }

    private fun createEncoder(size: Size, config: Config): MediaCodec {
        val format = MediaFormat.createVideoFormat(
            MediaFormat.MIMETYPE_VIDEO_AVC,
            size.width,
            size.height,
        )
        format.setInteger(
            MediaFormat.KEY_COLOR_FORMAT,
            MediaCodecInfo.CodecCapabilities.COLOR_FormatSurface,
        )
        format.setInteger(MediaFormat.KEY_BIT_RATE, config.bitrateKbps * 1000)
        format.setInteger(MediaFormat.KEY_FRAME_RATE, config.fps)
        format.setInteger(MediaFormat.KEY_I_FRAME_INTERVAL, 1)
        format.setInteger(
            MediaFormat.KEY_BITRATE_MODE,
            MediaCodecInfo.EncoderCapabilities.BITRATE_MODE_VBR,
        )
        format.setInteger(MediaFormat.KEY_LATENCY, 1)
        format.setInteger(MediaFormat.KEY_PRIORITY, 0)
        val codec = MediaCodec.createByCodecName(selectEncoder())
        codec.configure(format, null, null, MediaCodec.CONFIGURE_FLAG_ENCODE)
        return codec
    }

    private fun selectEncoder(): String {
        val encoders = MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.filter {
            it.isEncoder && it.supportedTypes.any { type ->
                type.equals(MediaFormat.MIMETYPE_VIDEO_AVC, ignoreCase = true)
            }
        }
        val hardware = encoders.filter {
            !it.name.startsWith("OMX.google") && !it.name.startsWith("c2.android")
        }
        val preferred = hardware.firstOrNull {
            it.name.startsWith("c2.qcom") || it.name.startsWith("OMX.qcom")
        }
        val chosen = preferred ?: hardware.firstOrNull() ?: encoders.firstOrNull()
        return chosen?.name ?: throw IllegalStateException("this phone has no H.264 encoder")
    }

    private fun rotationDegrees(): Int {
        val rotation = getSystemService(DisplayManager::class.java)
            ?.getDisplay(Display.DEFAULT_DISPLAY)
            ?.rotation
            ?: Surface.ROTATION_0
        val device = when (rotation) {
            Surface.ROTATION_90 -> 90
            Surface.ROTATION_180 -> 180
            Surface.ROTATION_270 -> 270
            else -> 0
        }
        val base = if (lensFacing == CameraCharacteristics.LENS_FACING_FRONT) {
            (sensorOrientation + device) % 360
        } else {
            (sensorOrientation - device + 360) % 360
        }
        return (base + userRotation) % 360
    }

    @Synchronized
    private fun stop() {
        generation.incrementAndGet()
        val workerHandler = handler
        val worker = thread
        val closingSession = session
        val closingCamera = camera
        val closingEncoder = encoder
        val closingSurface = surface
        val release = Runnable {
            runCatching { closingSession?.stopRepeating() }
            runCatching { closingSession?.close() }
            runCatching { closingCamera?.close() }
            runCatching { closingEncoder?.stop() }
            runCatching { closingEncoder?.release() }
            runCatching { closingSurface?.release() }
        }
        if (workerHandler != null) {
            workerHandler.post(release)
        } else {
            release.run()
        }
        worker?.quitSafely()
        session = null
        camera = null
        encoder = null
        surface = null
        requestBuilder = null
        characteristics = null
        thread = null
        handler = null
    }

    private fun updateRequest() {
        val workerHandler = handler ?: return
        val mine = generation.get()
        workerHandler.post {
            if (generation.get() != mine) {
                return@post
            }
            val builder = requestBuilder ?: return@post
            applyControls(builder)
            try {
                session?.setRepeatingRequest(builder.build(), null, workerHandler)
            } catch (error: Exception) {
                Log.e(TAG, "cannot update the capture request", error)
            }
        }
    }

    fun requestKeyFrame() {
        val encoder = encoder ?: return
        runCatching {
            encoder.setParameters(Bundle().apply {
                putInt(MediaCodec.PARAMETER_KEY_REQUEST_SYNC_FRAME, 0)
            })
        }
    }

    fun setBitrate(kbps: Int) {
        val encoder = encoder ?: return
        runCatching {
            encoder.setParameters(Bundle().apply {
                putInt(MediaCodec.PARAMETER_KEY_VIDEO_BITRATE, kbps * 1000)
            })
        }
    }

    fun setTorch(on: Boolean) {
        torch = on
        updateRequest()
    }

    fun setZoom(factor: Float) {
        zoom = factor.coerceAtLeast(1f)
        updateRequest()
    }

    fun setMirror(on: Boolean) {
        userMirror = on
    }

    fun setRotation(degrees: Int) {
        userRotation = ((degrees % 360) + 360) % 360
    }
}
