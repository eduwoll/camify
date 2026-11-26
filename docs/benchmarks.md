# Benchmarks

Preenchido a cada fase. Host de referência: Linux Mint 22.3, kernel 6.8,
xHCI USB 3.0 5 Gbps (Ivy Bridge), GTX 1060.

## M0 — medições iniciais

| Item | Valor | Observação |
|---|---|---|
| Aparelho | SM-G781B (Galaxy S20 FE 5G) | Android 13, Snapdragon 865 |
| Link USB | 480 Mbps | `bcdUSB 2.10`, cabo/porta USB 2.0 |
| Throughput ADB | 24,4 MB/s | 400 MB via `adb exec-out` |
| 1080p no Camera2 | 30 fps | `minFrameDuration` 33,3 ms |
| 60 fps | inexistente | só high-speed 120/240 |
| Raw 1080p30 NV12 | 93 MB/s | não cabe em USB 2.0 |
| Raw 720p30 NV12 | 27,6 MB/s | acima do medido |
| Raw 640x480@30 NV12 | 13,8 MB/s | cabe |

## M1 — H.264 1080p30

Pendente de medição com o pipeline completo.
