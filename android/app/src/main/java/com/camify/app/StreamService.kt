package com.camify.app

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Handler
import android.os.IBinder
import android.os.Looper

/**
 * Foreground service tipo "camera": mantém a captura e o socket ativos.
 */
class StreamService : Service() {
    companion object {
        const val ACTION_START = "com.camify.app.action.START"
        const val ACTION_STOP = "com.camify.app.action.STOP"

        const val EXTRA_CAMERA_ID = "cameraId"
        const val EXTRA_MODE = "mode"

        private const val CHANNEL_ID = "camify"
        private const val NOTIFICATION_ID = 1
    }

    private var sender: FrameSender? = null
    private var source: VideoSource? = null
    private val mainHandler = Handler(Looper.getMainLooper())
    private var stopping = false

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onCreate() {
        super.onCreate()
        createNotificationChannel()
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == ACTION_STOP) {
            stopEverything()
            return START_NOT_STICKY
        }
        startStreaming(intent)
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        stopEverything()
        super.onDestroy()
    }

    private fun startStreaming(intent: Intent?) {
        if (sender != null) return
        stopping = false

        // Precisa entrar em foreground rapidamente. Se o sistema recusar
        // (por exemplo, permissão de câmera revogada), encerra sem crash.
        try {
            startForegroundCompat("Iniciando câmera…")
        } catch (t: Throwable) {
            Status.lastError =
                "Falha ao iniciar serviço: ${t.message ?: t.javaClass.simpleName}"
            stopSelf()
            return
        }

        if (checkSelfPermission(Manifest.permission.CAMERA) !=
            PackageManager.PERMISSION_GRANTED
        ) {
            fail("Permissão de câmera não concedida")
            return
        }

        val cameraId = intent?.getStringExtra(EXTRA_CAMERA_ID) ?: "0"
        val requestedMode = intent?.getStringExtra(EXTRA_MODE)

        val cameras = try {
            Capabilities.enumerate(this)
        } catch (_: Throwable) {
            emptyList()
        }
        val camera = cameras.firstOrNull { it.id == cameraId } ?: cameras.firstOrNull()
        if (camera == null) {
            fail("Nenhuma câmera disponível")
            return
        }
        val mode = resolveMode(camera, requestedMode)
        if (mode == null) {
            fail("Nenhum modo compatível com ${camera.label}")
            return
        }

        Status.reset()
        Status.cameraLabel = camera.label
        Status.modeLabel = mode.label
        Status.running = true

        val frameSender = FrameSender(
            cameraId = camera.id,
            facing = camera.facing.wire,
            mode = mode,
            modes = camera.modes,
            onKeyframeRequest = { source?.requestKeyframe() },
            onError = { message ->
                mainHandler.post { fail(message) }
            }
        )
        sender = frameSender

        try {
            frameSender.start()
        } catch (t: Throwable) {
            fail("Falha no servidor TCP: ${t.message ?: t.javaClass.simpleName}")
            return
        }

        val videoSource: VideoSource = if (mode.codec == Codec.RAW) {
            RawCapture(
                context = applicationContext,
                cameraId = camera.id,
                mode = mode,
                sender = frameSender,
                onError = { message ->
                    mainHandler.post { fail(message) }
                }
            )
        } else {
            CameraStreamer(
                context = applicationContext,
                cameraId = camera.id,
                mode = mode,
                sender = frameSender,
                onError = { message ->
                    mainHandler.post { fail(message) }
                }
            )
        }
        source = videoSource
        videoSource.start()

        updateNotification()
    }

    /** Resolve o modo pedido pelo extra `mode` (id novo ou label antigo). */
    private fun resolveMode(camera: CameraInfo, requested: String?): Mode? {
        if (requested.isNullOrBlank()) return camera.modes.firstOrNull()

        camera.modes.firstOrNull { it.id == requested }?.let { return it }

        // Compatibilidade: label antigo "WxH@FPS", sempre H.264.
        camera.modes.firstOrNull {
            it.codec == Codec.H264 && it.legacyLabel == requested
        }?.let { return it }
        return camera.modes.firstOrNull { it.label == requested }
            ?: camera.modes.firstOrNull()
    }

    private fun fail(message: String) {
        Status.lastError = message
        stopEverything()
    }

    private fun stopEverything() {
        if (stopping) return
        stopping = true
        Status.running = false

        val currentSource = source
        source = null
        runCatching { currentSource?.stop() }

        val currentSender = sender
        sender = null
        runCatching { currentSender?.stop() }

        Status.clientConnected = false
        Status.fps = 0
        Status.kbps = 0
        Status.latencyMs = -1

        stopForeground(STOP_FOREGROUND_REMOVE)
        stopSelf()
    }

    // ------------------------------------------------------------------
    // Notificação
    // ------------------------------------------------------------------

    private fun createNotificationChannel() {
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        val channel = NotificationChannel(
            CHANNEL_ID,
            "Camify",
            NotificationManager.IMPORTANCE_LOW
        ).apply {
            description = "Transmissão da câmera"
            setShowBadge(false)
        }
        manager.createNotificationChannel(channel)
    }

    private fun startForegroundCompat(text: String) {
        val notification = buildNotification(text)
        startForeground(
            NOTIFICATION_ID,
            notification,
            ServiceInfo.FOREGROUND_SERVICE_TYPE_CAMERA
        )
    }

    private fun updateNotification() {
        val text = "${Status.cameraLabel} · ${Status.modeLabel}"
        try {
            val manager =
                getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
            manager.notify(NOTIFICATION_ID, buildNotification(text))
        } catch (_: Exception) {
            // Notificação é acessória.
        }
    }

    private fun buildNotification(text: String): Notification {
        val openIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP
        }
        val openPending = PendingIntent.getActivity(
            this,
            0,
            openIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        val stopIntent = Intent(this, StreamService::class.java).setAction(ACTION_STOP)
        val stopPending = PendingIntent.getService(
            this,
            1,
            stopIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE
        )

        return Notification.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.presence_video_online)
            .setContentTitle("Camify")
            .setContentText(text)
            .setOngoing(true)
            .setContentIntent(openPending)
            .addAction(
                android.R.drawable.ic_menu_close_clear_cancel,
                "Parar",
                stopPending
            )
            .build()
    }
}
