package com.camify.app

import android.os.SystemClock
import kotlin.math.abs

/**
 * Relógio único do protocolo: `elapsedRealtime` (CLOCK_BOOTTIME) em µs.
 *
 * O MediaCodec entrega PTS em `nanoTime` (CLOCK_MONOTONIC) e o ImageReader
 * entrega timestamp em `elapsedRealtime` neste aparelho. As duas bases diferem
 * pelo tempo em suspensão, então detectamos a origem e convertemos para a base
 * do protocolo (elapsedRealtime), que é a usada no PONG.
 */
object Clock {
    fun elapsedUs(): Long = SystemClock.elapsedRealtimeNanos() / 1000

    fun nanoUs(): Long = System.nanoTime() / 1000

    /** Converte um timestamp de câmera/encoder para elapsedRealtime em µs. */
    fun toElapsedUs(tsUs: Long): Long {
        val e = elapsedUs()
        val n = nanoUs()
        val distElapsed = abs(tsUs - e)
        val distNano = abs(tsUs - n)
        return if (distNano < distElapsed) tsUs + (e - n) else tsUs
    }
}
