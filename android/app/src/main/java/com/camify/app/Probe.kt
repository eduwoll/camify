package com.camify.app

import android.content.Context
import android.os.Build
import android.os.ParcelFileDescriptor
import android.util.Log
import java.io.FileOutputStream
import kotlin.concurrent.thread

/**
 * Probe de capacidades pelo próprio acessório AOA.
 *
 * O host (`camifyd --probe`) abre o acessório com o serial marcado como
 * `probe`; o app escreve o handshake de câmeras/modos no fd e fecha, sem
 * abrir câmera, encoder ou `StreamService`.
 */
object Probe {
    /** Marcador no serial do acessório: "serial|||probe" (sem abrir câmera). */
    const val MODE_PROBE = "probe"

    fun sendOverAccessory(
        context: Context,
        pfd: ParcelFileDescriptor,
        cameras: List<CameraInfo>,
        defaultCamera: CameraInfo?,
        onDone: () -> Unit = {}
    ) {
        val appContext = context.applicationContext
        thread(name = "camify-probe-aoa", isDaemon = true) {
            try {
                val all = cameras.ifEmpty { Capabilities.enumerate(appContext) }
                val default = defaultCamera
                    ?: all.firstOrNull { it.facing == Facing.FRONT }
                    ?: all.firstOrNull()
                val bytes = build(all, default)
                val out = FileOutputStream(pfd.fileDescriptor)
                out.write(bytes)
                out.flush()
                // Mantém o fd aberto por um instante para o host ler o
                // handshake; o finally fecha o ParcelFileDescriptor.
                Thread.sleep(800)
                Log.d("Camify", "probe AOA enviado: ${all.size} câmera(s)")
            } catch (t: Throwable) {
                Log.e("Camify", "probe AOA falhou: ${t.message ?: t.javaClass.simpleName}")
            } finally {
                runCatching { pfd.close() }
                runCatching { onDone() }
            }
        }
    }

    private fun build(cameras: List<CameraInfo>, default: CameraInfo?): ByteArray =
        Protocol.probeHandshake(
            device = Build.MODEL ?: "android",
            androidVersion = Build.VERSION.RELEASE ?: "?",
            sdk = Build.VERSION.SDK_INT,
            defaultCameraId = default?.id ?: "",
            facing = default?.facing?.wire ?: "",
            modes = default?.modes?.map { it.token }?.distinct().orEmpty(),
            cameras = cameras.map { it.id to it.label },
            modesByCamera = cameras.map { camera ->
                camera.id to camera.modes.map { mode -> mode.token }.distinct()
            }
        )
}
