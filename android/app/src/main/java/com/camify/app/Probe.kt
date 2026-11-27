package com.camify.app

import android.content.Context
import android.os.Build
import android.util.Log
import java.net.InetSocketAddress
import java.net.Socket
import kotlin.concurrent.thread

/**
 * Envia câmeras/modos ao host sem iniciar a captura.
 *
 * O `camifyd --probe` escuta em `127.0.0.1:<porta>` no PC e expõe essa porta
 * ao aparelho com `adb reverse`. A Activity recebe o extra `probePort`, abre
 * um socket de cliente e manda o handshake de probe (terminado por uma linha
 * vazia); o socket é fechado em seguida. Nada é iniciado no [StreamService].
 */
object Probe {
    const val EXTRA_PORT = "probePort"

    /** O `adb reverse` já existe antes do `am start`; a folga cobre atrasos. */
    private const val CONNECT_ATTEMPTS = 20
    private const val CONNECT_DELAY_MS = 250L

    fun sendAsync(
        context: Context,
        port: Int,
        cameras: List<CameraInfo>,
        defaultCamera: CameraInfo?
    ) {
        if (port <= 0) return
        val appContext = context.applicationContext
        thread(name = "camify-probe", isDaemon = true) {
            try {
                val all = cameras.ifEmpty { Capabilities.enumerate(appContext) }
                val default = defaultCamera
                    ?: all.firstOrNull { it.facing == Facing.FRONT }
                    ?: all.firstOrNull()
                connectAndSend(port, build(all, default))
                Log.d("Camify", "probe enviado: ${all.size} câmera(s), porta $port")
            } catch (t: Throwable) {
                Log.e("Camify", "probe falhou: ${t.message ?: t.javaClass.simpleName}")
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

    private fun connectAndSend(port: Int, bytes: ByteArray) {
        var last: Throwable? = null
        for (attempt in 1..CONNECT_ATTEMPTS) {
            try {
                Socket().use { socket ->
                    socket.connect(InetSocketAddress("127.0.0.1", port), 500)
                    socket.getOutputStream().apply {
                        write(bytes)
                        flush()
                    }
                    // Espera o host fechar depois de ler o handshake. Se o
                    // socket fechar junto com o write, o `adb reverse` pode
                    // descartar o buffer antes de encaminhá-lo.
                    socket.soTimeout = 5000
                    runCatching { socket.getInputStream().read() }
                }
                return
            } catch (t: Throwable) {
                last = t
                if (attempt < CONNECT_ATTEMPTS) {
                    try {
                        Thread.sleep(CONNECT_DELAY_MS)
                    } catch (_: InterruptedException) {
                        return
                    }
                }
            }
        }
        throw last ?: IllegalStateException("sem conexão com o host")
    }
}
