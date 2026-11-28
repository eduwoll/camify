package com.camify.app

import java.net.Inet4Address
import java.net.NetworkInterface
import java.net.SocketException

/** Endereço IPv4 de uma interface local. */
data class LocalAddress(val interfaceName: String, val address: String)

/**
 * Lê os IPv4 da rede local para o app mostrar ao usuário no modo Wi-Fi.
 *
 * Não usa `WifiManager`: listar as interfaces serve para Wi-Fi, hotspot e
 * Ethernet, sem exigir permissões de localização/estado do Wi-Fi.
 */
object WifiIp {
    fun addresses(): List<LocalAddress> {
        val result = mutableListOf<LocalAddress>()
        try {
            val interfaces = NetworkInterface.getNetworkInterfaces() ?: return emptyList()
            for (networkInterface in interfaces) {
                if (!networkInterface.isUp || networkInterface.isLoopback) continue
                val name = networkInterface.name
                if (isNonLan(name)) continue
                for (address in networkInterface.inetAddresses) {
                    if (address !is Inet4Address) continue
                    if (address.isLoopbackAddress || address.isLinkLocalAddress) continue
                    // Fora das interfaces usuais, só mostra endereço privado
                    // (evita o IP público da operadora em rmnet/ccmni).
                    if (rank(name) == 3 && !address.isSiteLocalAddress) continue
                    val host = address.hostAddress ?: continue
                    result += LocalAddress(name, host)
                }
            }
        } catch (_: SocketException) {
            return emptyList()
        } catch (_: Throwable) {
            return emptyList()
        }

        // Wi-Fi primeiro; depois hotspot (ap*) e Ethernet.
        return result.sortedWith(
            compareBy<LocalAddress>({ rank(it.interfaceName) }, { it.interfaceName })
        )
    }

    private fun rank(name: String): Int = when {
        name.startsWith("wlan") -> 0
        name.startsWith("ap") -> 1
        name.startsWith("eth") -> 2
        else -> 3
    }

    /** Interfaces de celular/VPN que não servem para o PC conectar. */
    private fun isNonLan(name: String): Boolean =
        name.startsWith("rmnet") ||
            name.startsWith("ccmni") ||
            name.startsWith("pdp") ||
            name.startsWith("tun") ||
            name.startsWith("ppp") ||
            name.startsWith("clat") ||
            name.startsWith("dummy")
}
