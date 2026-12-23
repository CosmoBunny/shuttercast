package app.shuttercast

import android.content.Context
import android.content.Intent

object Commands {
    @Volatile
    var context: Context? = null

    @JvmStatic
    fun startCamera(width: Int, height: Int, fps: Int, bitrateKbps: Int, cameraId: String) {
        val context = context ?: return
        val intent = Intent(context, CameraService::class.java).apply {
            putExtra("width", width)
            putExtra("height", height)
            putExtra("fps", fps)
            putExtra("bitrate", bitrateKbps)
            putExtra("camera", cameraId)
        }
        context.startForegroundService(intent)
    }

    @JvmStatic
    fun stopCamera() {
        context?.stopService(Intent(context, CameraService::class.java))
    }

    @JvmStatic
    fun requestKeyFrame() {
        CameraService.instance?.requestKeyFrame()
    }

    @JvmStatic
    fun setBitrate(kbps: Int) {
        CameraService.instance?.setBitrate(kbps)
    }

    @JvmStatic
    fun setTorch(on: Boolean) {
        CameraService.instance?.setTorch(on)
    }

    @JvmStatic
    fun setZoom(factor: Float) {
        CameraService.instance?.setZoom(factor)
    }

    @JvmStatic
    fun setMirror(on: Boolean) {
        CameraService.instance?.setMirror(on)
    }

    @JvmStatic
    fun setRotation(degrees: Int) {
        CameraService.instance?.setRotation(degrees)
    }
}
