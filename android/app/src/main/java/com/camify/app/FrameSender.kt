package com.camify.app

import android.os.Build
import android.os.ParcelFileDescriptor
import android.os.SystemClock
import android.util.Log
import java.io.BufferedInputStream
import java.io.BufferedOutputStream
import java.io.FileInputStream
import java.io.FileOutputStream
import java.io.IOException
import java.io.InputStream
import java.io.OutputStream
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.ServerSocket
import java.net.Socket
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.concurrent.ArrayBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicLong
import kotlin.concurrent.thread

/**
 * Servidor TCP local (127.0.0.1:5000) **ou** transporte AOA: handshake
 * textual, frames binários, controle de keyframe e PING/PONG.
 *
 * Com [accessory] preenchido, o app já foi iniciado pelo intent de acessório
 * e os streams vêm do fd USB; nenhum `ServerSocket` é aberto.
 */
class FrameSender(
    private val cameraId: String,
    private val facing: String,
    private val mode: Mode,
    private val modes: List<Mode>,
    /** Todas as câmeras do aparelho: (id, rótulo) para a GUI. */
    private val cameras: List<Pair<String, String>>,
    private val onKeyframeRequest: () -> Unit,
    /** O host pediu para encerrar a transmissão (comando TEXT `stop`). */
    private val onStopRequest: () -> Unit,
    private val onError: (String) -> Unit,
    /** Quando presente, transmite pelo fd do acessório AOA em vez de TCP. */
    private val accessory: ParcelFileDescriptor? = null,
    /** Quando presente, transmite pela conexão Wi-Fi em vez de TCP local. */
    private val wifiSocket: Socket? = null
) {
    companion object {
        private const val VIDEO_SLOT_CAPACITY = 1
        private const val CONTROL_QUEUE_CAPACITY = 8
        private const val MAX_INBOUND_PAYLOAD = 8 * 1024 * 1024
        private const val SEND_BUFFER = 512 * 1024
        private const val RECV_BUFFER = 64 * 1024
    }

    private data class OutFrame(
        val type: Int,
        val format: Int,
        val flags: Int,
        val ptsUs: Long,
        val width: Int,
        val height: Int,
        val payload: ByteArray,
        /** Instante em que o frame entrou no slot (para descarte por idade). */
        val queuedAtUs: Long = Clock.elapsedUs()
    )

    /** Slot único de vídeo: o frame mais novo sobrescreve o anterior. */
    private val videoQueue = ArrayBlockingQueue<OutFrame>(VIDEO_SLOT_CAPACITY)
    /** CSD/controle não pode ser sobrescrito por vídeo. */
    private val controlQueue = ArrayBlockingQueue<OutFrame>(CONTROL_QUEUE_CAPACITY)

    /** Acima de ~1,5 intervalo de frame, o vídeo esperou demais: descarta. */
    private val maxVideoWaitUs: Long = 1_500_000L / mode.fps.coerceAtLeast(1)
    private val writeLock = Any()
    private val nextFrameId = AtomicLong(0)

    @Volatile private var running = false
    @Volatile private var serverSocket: ServerSocket? = null
    @Volatile private var clientSocket: Socket? = null
    /** Saída do cliente atual, para textos que precisam sair na hora. */
    @Volatile private var clientOut: OutputStream? = null
    @Volatile private var lastCsd: ByteArray? = null
    /** Enquanto now < pauseUntilUs, o vídeo é descartado para drenar o link. */
    @Volatile private var pauseUntilUs = 0L
    /** Último tráfego recebido do host (PING/TEXT); watchdog do AOA. */
    @Volatile private var lastHostActivityUs = 0L
    /** Limite de fps de envio para não encher o link (0 = sem limite). */
    @Volatile private var maxFpsCap = 0
    /** Próximo instante permitido (token bucket) para o cap de fps. */
    private var nextVideoSendUs = 0L

    private var acceptThread: Thread? = null
    private var accessoryThread: Thread? = null
    private var wifiThread: Thread? = null
    private var writerThread: Thread? = null
    private var statsThread: Thread? = null

    @Synchronized
    fun start() {
        if (running) return
        running = true
        Status.clientConnected = false
        if (wifiSocket != null) {
            wifiThread = thread(name = "camify-wifi-stream", isDaemon = true) {
                handleWifi(wifiSocket)
            }
        } else if (accessory != null) {
            accessoryThread = thread(name = "camify-accessory", isDaemon = true) {
                handleAccessory(accessory)
            }
        } else {
            acceptThread = thread(name = "camify-accept", isDaemon = true) { acceptLoop() }
        }
        statsThread = thread(name = "camify-stats", isDaemon = true) { statsLoop() }
    }

    /** Enfileira um frame de vídeo (H.264/HEVC/MPEG-4 ou NV12 compacto). */
    fun sendVideo(
        bytes: ByteArray,
        ptsUs: Long,
        keyframe: Boolean,
        format: Int = Protocol.FORMAT_H264
    ) {
        if (!running || !Status.clientConnected) return
        if (Clock.elapsedUs() < pauseUntilUs) {
            Status.framesDropped++
            return
        }
        val cap = maxFpsCap
        if (cap > 0) {
            val now = Clock.elapsedUs()
            val intervalUs = 1_000_000L / cap
            if (nextVideoSendUs == 0L) {
                nextVideoSendUs = now + intervalUs
            } else if (now < nextVideoSendUs) {
                Status.framesDropped++
                return
            } else {
                // Acumula o crédito, mas nunca deixa passar mais de um frame.
                nextVideoSendUs = maxOf(nextVideoSendUs + intervalUs, now)
            }
        }
        val flags = if (keyframe) Protocol.FLAG_KEYFRAME else 0
        val frame = OutFrame(
            type = Protocol.TYPE_VIDEO,
            format = format,
            flags = flags,
            ptsUs = ptsUs,
            width = mode.w,
            height = mode.h,
            payload = bytes
        )
        if (!videoQueue.offer(frame)) {
            // Último frame vence: descarta o que estava esperando.
            videoQueue.poll()
            if (!videoQueue.offer(frame)) {
                Status.framesDropped++
            } else {
                Status.framesDropped++
            }
        }
    }

    /** Guarda o CSD mais recente e o envia ao cliente atual, se houver. */
    fun sendCodecConfig(csd: ByteArray, format: Int = Protocol.FORMAT_H264) {
        if (csd.isEmpty()) return
        lastCsd = csd.copyOf()
        if (!running || !Status.clientConnected) return
        val frame = OutFrame(
            type = Protocol.TYPE_CODEC_CONFIG,
            format = format,
            flags = 0,
            ptsUs = 0L,
            width = mode.w,
            height = mode.h,
            payload = csd.copyOf()
        )
        if (!controlQueue.offer(frame)) {
            // Controle é raro; se lotar, descarta o mais antigo e mantém o novo.
            controlQueue.poll()
            if (!controlQueue.offer(frame)) {
                Status.framesDropped++
            }
        }
    }

    /** Envia um texto de status ao host (ex.: câmera trocada). */
    fun sendText(text: String) {
        if (!running || !Status.clientConnected) return
        val bytes = text.toByteArray(Charsets.UTF_8)
        val frame = OutFrame(
            type = Protocol.TYPE_TEXT,
            format = Protocol.FORMAT_NONE,
            flags = 0,
            ptsUs = 0L,
            width = mode.w,
            height = mode.h,
            payload = bytes
        )
        if (!controlQueue.offer(frame)) {
            controlQueue.poll()
            controlQueue.offer(frame)
        }
    }

    /**
     * Envia um texto imediatamente, sem passar pela fila. Usado no aviso
     * `stopped`, que precisa sair antes de o socket ser fechado.
     */
    fun sendTextNow(text: String) {
        if (!running) return
        val output = clientOut ?: return
        val payload = text.toByteArray(Charsets.UTF_8)
        val header = Protocol.header(
            type = Protocol.TYPE_TEXT,
            payloadSize = payload.size,
            format = Protocol.FORMAT_NONE,
            width = mode.w,
            height = mode.h
        )
        synchronized(writeLock) {
            runCatching {
                output.write(header)
                output.write(payload)
                output.flush()
            }.onFailure {
                closeQuietly(clientSocket)
            }
        }
    }

    @Synchronized
    fun stop() {
        if (!running && serverSocket == null && clientSocket == null &&
            accessoryThread == null && wifiThread == null
        ) {
            return
        }
        running = false

        closeQuietly(serverSocket)
        serverSocket = null
        closeQuietly(clientSocket)
        clientSocket = null
        clientOut = null
        // Fechar o fd/socket desbloqueia leituras e escritas pendentes.
        runCatching { accessory?.close() }
        runCatching { wifiSocket?.close() }
        videoQueue.clear()
        controlQueue.clear()

        val accept = acceptThread
        val accessoryWorker = accessoryThread
        val wifiWorker = wifiThread
        val writer = writerThread
        val stats = statsThread
        acceptThread = null
        accessoryThread = null
        wifiThread = null
        writerThread = null
        statsThread = null

        val current = Thread.currentThread()
        if (accept != null && accept !== current) {
            accept.interrupt()
            runCatching { accept.join(1000) }
        }
        if (accessoryWorker != null && accessoryWorker !== current) {
            accessoryWorker.interrupt()
            runCatching { accessoryWorker.join(1000) }
        }
        if (wifiWorker != null && wifiWorker !== current) {
            wifiWorker.interrupt()
            runCatching { wifiWorker.join(1000) }
        }
        if (writer != null && writer !== current) {
            writer.interrupt()
            runCatching { writer.join(500) }
        }
        if (stats != null && stats !== current) {
            stats.interrupt()
            runCatching { stats.join(300) }
        }

        Status.clientConnected = false
        Status.fps = 0
        Status.kbps = 0
    }

    private fun acceptLoop() {
        var socket: ServerSocket? = null
        try {
            val server = ServerSocket()
            server.reuseAddress = true
            server.bind(InetSocketAddress(InetAddress.getByName("127.0.0.1"), Protocol.PORT))
            socket = server
            serverSocket = server

            while (running) {
                val client = try {
                    server.accept()
                } catch (e: IOException) {
                    if (running) fail("Falha ao aceitar conexão: ${e.message ?: "socket fechado"}")
                    break
                }

                if (!running) {
                    closeQuietly(client)
                    break
                }

                try {
                    handleClient(client)
                } catch (_: Exception) {
                    // Sessão encerrada (reset, timeout etc.); volta a aceitar.
                }
            }
        } catch (e: Exception) {
            if (running) fail("Servidor TCP: ${e.message ?: e.javaClass.simpleName}")
        } finally {
            closeQuietly(socket)
            serverSocket = null
        }
    }

    private fun handleClient(socket: Socket) {
        try {
            socket.tcpNoDelay = true
            socket.soTimeout = 0
            socket.sendBufferSize = SEND_BUFFER
            socket.receiveBufferSize = RECV_BUFFER

            val out = BufferedOutputStream(socket.getOutputStream(), 256 * 1024)
            val input = BufferedInputStream(socket.getInputStream(), RECV_BUFFER)

            clientSocket = socket
            handleStream(input, out, { socket.isClosed }, { closeQuietly(socket) })
        } catch (_: Exception) {
            // Conexão caiu; limpeza no finally do handleStream.
        } finally {
            if (clientSocket === socket) clientSocket = null
        }
    }

    /** Transmite pelo fd do acessório AOA (sem socket TCP). */
    private fun handleAccessory(pfd: ParcelFileDescriptor) {
        try {
            val out = BufferedOutputStream(FileOutputStream(pfd.fileDescriptor), 256 * 1024)
            val input = BufferedInputStream(FileInputStream(pfd.fileDescriptor), RECV_BUFFER)
            handleStream(input, out, { !running }, { runCatching { pfd.close() } })
            if (running) {
                // O host resetou/desconectou o acessório sem pedir `stop`.
                Log.w("Camify", "transporte AOA encerrado sem pedido de stop")
                onError("acessório USB desconectado")
            } else {
                Log.d("Camify", "transporte AOA encerrado")
            }
        } catch (t: Throwable) {
            if (running) {
                Log.w("Camify", "AOA encerrado: ${t.message ?: t.javaClass.simpleName}")
                onError("acessório USB desconectado")
            }
        }
    }

    /** Transmite pela conexão Wi-Fi (socket dedicado da sessão). */
    private fun handleWifi(socket: Socket) {
        try {
            runCatching { socket.tcpNoDelay = true }
            runCatching { socket.sendBufferSize = SEND_BUFFER }
            runCatching { socket.receiveBufferSize = RECV_BUFFER }
            val out = BufferedOutputStream(socket.getOutputStream(), 256 * 1024)
            val input = BufferedInputStream(socket.getInputStream(), RECV_BUFFER)
            handleStream(input, out, { socket.isClosed }, { closeQuietly(socket) })
            if (running) {
                // O host fechou a conexão sem pedir `stop`; o serviço volta
                // a aceitar novas sessões Wi-Fi.
                Log.w("Camify", "transporte Wi-Fi encerrado sem pedido de stop")
                onError("conexão Wi-Fi encerrada")
            } else {
                Log.d("Camify", "transporte Wi-Fi encerrado")
            }
        } catch (t: Throwable) {
            if (running) {
                Log.w("Camify", "Wi-Fi encerrado: ${t.message ?: t.javaClass.simpleName}")
                onError("conexão Wi-Fi encerrada")
            }
        }
    }

    /**
     * Handshake + writer + reader para qualquer transporte. O `close` do
     * chamador encerra o socket/fd; aqui cuidamos das filas e do writer.
     */
    private fun handleStream(
        input: InputStream,
        out: OutputStream,
        isClosed: () -> Boolean,
        close: () -> Unit
    ) {
        var writer: Thread? = null
        try {
            videoQueue.clear()
            controlQueue.clear()

            synchronized(writeLock) {
                out.write(handshakeBytes())
                out.flush()
            }

            Status.clientConnected = true
            clientOut = out
            lastHostActivityUs = Clock.elapsedUs()

            // Modos com encoder (H.264/HEVC/MPEG-4) reenviam o CSD ao conectar.
            if (mode.codec != Codec.RAW) {
                lastCsd?.let { csd ->
                    controlQueue.offer(
                        OutFrame(
                            type = Protocol.TYPE_CODEC_CONFIG,
                            format = mode.codec.format,
                            flags = 0,
                            ptsUs = 0L,
                            width = mode.w,
                            height = mode.h,
                            payload = csd.copyOf()
                        )
                    )
                }
            }

            writer = thread(name = "camify-writer", isDaemon = true) {
                writerLoop(out, isClosed)
            }
            writerThread = writer

            // Garante um ponto de entrada decodificável (modos com encoder).
            if (mode.codec != Codec.RAW) {
                runCatching { onKeyframeRequest() }
            }

            readerLoop(input, out, isClosed)
        } catch (_: Exception) {
            // Conexão caiu; limpeza no finally.
        } finally {
            Status.clientConnected = false
            clientOut = null
            videoQueue.clear()
            controlQueue.clear()
            close()
            val w = writer
            if (w != null && w !== Thread.currentThread()) {
                w.interrupt()
                runCatching { w.join(300) }
            }
            if (writerThread === w) writerThread = null
        }
    }

    private fun handshakeBytes(): ByteArray = Protocol.handshake(
        device = Build.MODEL ?: "android",
        androidVersion = Build.VERSION.RELEASE ?: "?",
        sdk = Build.VERSION.SDK_INT,
        cameraId = cameraId,
        facing = facing,
        width = mode.w,
        height = mode.h,
        fps = mode.fps,
        bitrate = mode.bitrate,
        codec = mode.codec.handshake,
        mode = mode.selectionToken,
        modes = modes.map { it.selectionToken }.distinct(),
        cameras = cameras
    )

    private fun writerLoop(out: OutputStream, isClosed: () -> Boolean) {
        try {
            while (running && !isClosed()) {
                // Controle primeiro; depois o slot de vídeo mais recente.
                val frame = controlQueue.poll()
                    ?: videoQueue.poll(200, TimeUnit.MILLISECONDS)
                    ?: continue

                if (frame.type == Protocol.TYPE_VIDEO) {
                    val waitedUs = Clock.elapsedUs() - frame.queuedAtUs
                    if (waitedUs > maxVideoWaitUs) {
                        // Chegou tarde demais para valer a pena enviar.
                        Status.framesDropped++
                        continue
                    }
                }

                val frameId = if (frame.type == Protocol.TYPE_VIDEO) {
                    nextFrameId.incrementAndGet() and 0xFFFFFFFFL
                } else {
                    0L
                }

                val header = Protocol.header(
                    type = frame.type,
                    payloadSize = frame.payload.size,
                    format = frame.format,
                    flags = frame.flags,
                    frameId = frameId,
                    ptsUs = frame.ptsUs,
                    width = frame.width,
                    height = frame.height
                )

                synchronized(writeLock) {
                    out.write(header)
                    out.write(frame.payload)
                    out.flush()
                }

                Status.bytesSent += (header.size + frame.payload.size).toLong()

                if (frame.type == Protocol.TYPE_VIDEO) {
                    Status.framesSent++
                    if (frame.ptsUs > 0) {
                        val nowUs = Clock.elapsedUs()
                        if (nowUs >= frame.ptsUs) {
                            val sample = ((nowUs - frame.ptsUs) / 1000).toInt()
                            val previous = Status.latencyMs
                            Status.latencyMs = if (previous < 0) sample else (previous * 3 + sample) / 4
                        }
                    }
                    if (Status.framesSent % 30L == 1L) {
                        Log.d("Camify", "send_lat=${Status.latencyMs}ms queue=${videoQueue.size}")
                    }
                }
            }
        } catch (_: InterruptedException) {
            // Parada normal.
        } catch (t: Exception) {
            // O handleStream fecha o transporte no finally; avisa o serviço
            // para ele não continuar codificando sem host (fd zumbi).
            if (running) {
                Log.w("Camify", "writer AOA falhou: ${t.message ?: t.javaClass.simpleName}")
                onError("falha ao enviar no transporte")
            }
        }
    }

    private fun readerLoop(input: InputStream, out: OutputStream, isClosed: () -> Boolean) {
        val header = ByteArray(Protocol.HEADER_SIZE)
        while (running && !isClosed()) {
            if (!readFully(input, header, 0, header.size)) break
            val parsed = Protocol.parseHeader(header) ?: break
            if (parsed.payloadSize > MAX_INBOUND_PAYLOAD) break
            lastHostActivityUs = Clock.elapsedUs()

            val payload = ByteArray(parsed.payloadSize)
            if (payload.isNotEmpty() && !readFully(input, payload, 0, payload.size)) break

            when (parsed.type) {
                Protocol.TYPE_TEXT -> {
                    val text = String(payload, Charsets.UTF_8)
                    for (line in text.lineSequence()) {
                        val trimmed = line.trim()
                        if (trimmed.startsWith("rate=")) {
                            val fps = trimmed.removePrefix("rate=")
                                .substringBefore(' ').toIntOrNull() ?: 0
                            if (fps in 0..120) {
                                maxFpsCap = fps
                                Log.d("Camify", "rate cap ${fps} fps")
                            }
                        } else if (trimmed.startsWith("pause=")) {
                            val ms = trimmed.removePrefix("pause=")
                                .substringBefore(' ').toLongOrNull() ?: 0L
                            if (ms in 1..5000) {
                                pauseUntilUs = Clock.elapsedUs() + ms * 1000
                                videoQueue.clear()
                                Log.d("Camify", "pause ${ms}ms (drenando link)")
                            }
                        } else if (trimmed.startsWith("link=")) {
                            val value = trimmed.removePrefix("link=").substringBefore(' ')
                                .toLongOrNull()
                            if (value != null && value > 0) {
                                Status.linkBytesPerSec = value
                                Log.d("Camify", "link=${value / 1_000_000} MB/s")
                            }
                        } else if (trimmed.equals(
                                Protocol.CMD_REQUEST_KEYFRAME, ignoreCase = true
                            )
                        ) {
                            runCatching { onKeyframeRequest() }
                        } else if (trimmed.equals(Protocol.CMD_STOP, ignoreCase = true)) {
                            Log.d("Camify", "stop solicitado pelo host")
                            runCatching { onStopRequest() }
                        }
                    }
                }

                Protocol.TYPE_PING -> {
                    if (payload.size >= 8) sendPong(payload, out)
                }
            }
        }
    }

    private fun sendPong(pingPayload: ByteArray, out: OutputStream) {
        val hostTs = ByteBuffer.wrap(pingPayload, 0, 8)
            .order(ByteOrder.LITTLE_ENDIAN)
            .long
        val deviceTs = Clock.elapsedUs()

        val body = ByteBuffer.allocate(16)
            .order(ByteOrder.LITTLE_ENDIAN)
            .putLong(hostTs)
            .putLong(deviceTs)
            .array()

        val header = Protocol.header(
            type = Protocol.TYPE_PONG,
            payloadSize = body.size,
            format = Protocol.FORMAT_NONE,
            ptsUs = deviceTs
        )

        synchronized(writeLock) {
            out.write(header)
            out.write(body)
            out.flush()
        }
    }

    private fun statsLoop() {
        var lastFrames = Status.framesSent
        var lastBytes = Status.bytesSent
        var lastTime = SystemClock.elapsedRealtime()

        while (running) {
            try {
                Thread.sleep(1000)
            } catch (_: InterruptedException) {
                break
            }
            if (!running) break

            val now = SystemClock.elapsedRealtime()
            val elapsed = (now - lastTime).coerceAtLeast(1)
            val frames = Status.framesSent - lastFrames
            val bytes = Status.bytesSent - lastBytes

            Status.fps = frames.toInt()
            Status.kbps = ((bytes * 8) / elapsed).toInt()

            lastFrames = Status.framesSent
            lastBytes = Status.bytesSent
            lastTime = now

            // O host sai sem FIN quando morre/reseta; sem PING/texto por
            // vários segundos o fd pode ficar zumbi. Encerra o transporte.
            val last = lastHostActivityUs
            if (Status.clientConnected && last > 0) {
                val idleMs = (Clock.elapsedUs() - last) / 1000
                if (idleMs > 6_000) {
                    Log.w("Camify", "host inativo há ${idleMs}ms; encerrando transporte")
                    fail("host inativo no transporte")
                    return
                }
            }
        }
    }

    private fun fail(message: String) {
        if (!running) return
        running = false
        Status.lastError = message
        closeQuietly(serverSocket)
        closeQuietly(clientSocket)
        runCatching { accessory?.close() }
        onError(message)
    }

    private fun readFully(input: InputStream, buffer: ByteArray, offset: Int, length: Int): Boolean {
        var position = offset
        val end = offset + length
        while (position < end) {
            val count = input.read(buffer, position, end - position)
            if (count < 0) return false
            position += count
        }
        return true
    }

    private fun closeQuietly(closeable: java.io.Closeable?) {
        runCatching { closeable?.close() }
    }
}
