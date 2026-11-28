package com.camify.app

import android.os.Build

/**
 * Handshake de capacidades enviado pelo próprio acessório AOA.
 *
 * O host abre o acessório com o serial marcado como `probe`. No controle
 * persistente o `StreamService` escreve este handshake uma única vez e fica
 * lendo comandos `start …`/`stop` no mesmo fd; no probe avulso o host fecha o
 * acessório logo depois. Nenhum dos dois abre câmera só para enumerar.
 */
object Probe {
    /** Marcador no serial do acessório: "serial|||probe" (sem abrir câmera). */
    const val MODE_PROBE = "probe"

    /** Handshake de capacidades usado pelo probe/controle persistente. */
    fun handshake(cameras: List<CameraInfo>, default: CameraInfo?): ByteArray =
        Protocol.probeHandshake(
            device = Build.MODEL ?: "android",
            androidVersion = Build.VERSION.RELEASE ?: "?",
            sdk = Build.VERSION.SDK_INT,
            defaultCameraId = default?.id ?: "",
            facing = default?.facing?.wire ?: "",
            modes = default?.modes?.map { it.selectionToken }?.distinct().orEmpty(),
            cameras = cameras.map { it.id to it.label },
            modesByCamera = cameras.map { camera ->
                camera.id to camera.modes.map { mode -> mode.selectionToken }.distinct()
            }
        )
}
