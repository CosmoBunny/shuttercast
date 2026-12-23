package app.shuttercast

import android.Manifest
import android.app.NativeActivity
import android.content.Context
import android.graphics.SurfaceTexture
import android.hardware.camera2.CameraCharacteristics
import android.hardware.camera2.CameraManager
import android.net.ConnectivityManager
import android.net.wifi.WifiManager
import android.os.Build
import android.os.Bundle
import android.util.Log
import java.net.Inet4Address

class MainActivity : NativeActivity() {
    private var multicastLock: WifiManager.MulticastLock? = null

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        Commands.context = applicationContext
        requestPermissions(
            arrayOf(Manifest.permission.CAMERA, Manifest.permission.POST_NOTIFICATIONS),
            1,
        )
        val wifi = applicationContext.getSystemService(Context.WIFI_SERVICE) as WifiManager
        multicastLock = wifi.createMulticastLock("shuttercast-mdns").apply {
            setReferenceCounted(false)
            acquire()
        }
        Native.start(
            localAddress(),
            Build.MODEL,
            Build.MODEL,
            "Android " + Build.VERSION.RELEASE,
            filesDir.absolutePath,
        )
        Native.setCameraInfo(cameraInfo())
    }

    override fun onDestroy() {
        multicastLock?.release()
        multicastLock = null
        super.onDestroy()
    }

    private fun localAddress(): String {
        val manager = getSystemService(ConnectivityManager::class.java) ?: return ""
        val network = manager.activeNetwork ?: return ""
        val properties = manager.getLinkProperties(network) ?: return ""
        return properties.linkAddresses
            .map { it.address }
            .firstOrNull { it is Inet4Address && !it.isLoopbackAddress }
            ?.hostAddress
            ?: ""
    }

    private fun cameraInfo(): Array<String> {
        val manager = getSystemService(CameraManager::class.java) ?: return emptyArray()
        return manager.cameraIdList.mapNotNull { id ->
            runCatching {
                val characteristics = manager.getCameraCharacteristics(id)
                val facing = when (characteristics.get(CameraCharacteristics.LENS_FACING)) {
                    CameraCharacteristics.LENS_FACING_FRONT -> "front"
                    CameraCharacteristics.LENS_FACING_BACK -> "back"
                    else -> "external"
                }
                val rotation = characteristics.get(CameraCharacteristics.SENSOR_ORIENTATION) ?: 0
                val sizes = characteristics
                    .get(CameraCharacteristics.SCALER_STREAM_CONFIGURATION_MAP)
                    ?.getOutputSizes(SurfaceTexture::class.java)
                    ?: emptyArray()
                val largest = sizes.maxByOrNull { it.width.toLong() * it.height }
                val fps = characteristics
                    .get(CameraCharacteristics.CONTROL_AE_AVAILABLE_TARGET_FPS_RANGES)
                    ?.maxOfOrNull { it.upper }
                    ?: 30
                val label = when (facing) {
                    "front" -> "Front camera"
                    "back" -> "Back camera"
                    else -> "External camera"
                }
                val width = largest?.width ?: 1920
                val height = largest?.height ?: 1080
                "$id|$label|$facing|$rotation|$width|$height|$fps"
            }.getOrElse {
                Log.w("Shuttercast", "cannot read camera $id", it)
                null
            }
        }.toTypedArray()
    }
}
