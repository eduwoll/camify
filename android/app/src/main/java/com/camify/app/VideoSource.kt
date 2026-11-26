package com.camify.app

/**
 * Fonte de vídeo do serviço: H.264 via MediaCodec ou raw NV12.
 */
interface VideoSource {
    fun start()
    fun stop()
    fun requestKeyframe()
}
