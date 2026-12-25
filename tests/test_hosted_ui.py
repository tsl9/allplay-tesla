"""Check the 2026.2.11 hosted UI artifacts without loading or running them."""
from pathlib import Path
import re
import subprocess
import sys


# Independent of the selected CMake profile, from ADAPTATION_REPORT.md section 1.
HOST_IDS = {
    "QtCarGUI": b"814aa74a8a9724d1871e6e21937a788ecae46625",
    "QtCarUIFramework": b"b06c37e5ad5a3c28852f9787a319640a80ed81c7",
    "QtCore": b"2380f0bd498767b9d3a4ca98cdbdea496ea211ee",
}
MISSING_APIS = (
    "setIconFilepath(",
    "isControlsPanelOpen(",
    "voiceCardsVisible(",
    "TypedDataValue<ADDWSystemStatusDataValueDataHolder>::variant()",
)
OTA_CHECKS = ("checkSentinelFileName", "shouldRequestCurrentServiceFirmare")
EXCLUDED_BACKEND_STRINGS = (b"ptrace_call", b"allplay_sched4.so", b"apparmor_parser",
                            b"/sys/kernel/security/xpin")


def check(plugin, backend, full=False):
    symbols = subprocess.check_output(["nm", "-D", "-C", str(plugin.resolve())], text=True)
    if not re.search(r"^[0-9a-fA-F]+[ \t]+[TW][ \t]+LoadPlugin(?:@@\S+)?$", symbols, re.M):
        raise SystemExit(f"{plugin} does not export LoadPlugin")
    for line in symbols.splitlines():
        # GNU nm uses lower-case w/v for weak undefined symbols.
        if re.match(r"^\s*[Uwv]\s+", line) and any(api in line for api in MISSING_APIS + OTA_CHECKS):
            raise SystemExit(f"{plugin} has an unexpected host import: {line.strip()}")

    data = plugin.read_bytes()
    # This signature is unique to the shift subscription. An optimized
    # plugin used to discard the lookup result and always report "poll".
    if b"ShiftStateDataValueChanged(ShiftStateDataValue*)\x00" not in data:
        raise SystemExit(f"{plugin} lacks the typed shift signal lookup")
    for name in OTA_CHECKS:
        if name.encode() not in data:
            raise SystemExit(f"{plugin} lacks the dynamic OTA lookup for {name}")
    for library, build_id in HOST_IDS.items():
        if build_id not in data:
            raise SystemExit(f"{plugin} lacks the 2026.2.11 {library} Build ID")

    data = backend.read_bytes()
    if not data.startswith(b"\x7fELF"):
        raise SystemExit(f"{backend} is not an ELF executable")
    if full:
        # The full package includes the AppBox launcher injection backend.
        for marker in (b"ptrace_call", b"allplay_sched4.so"):
            if marker not in data:
                raise SystemExit(f"{backend} lacks AppBox reference {marker.decode()}")
    else:
        for marker in EXCLUDED_BACKEND_STRINGS:
            if marker in data:
                raise SystemExit(f"{backend} contains excluded reference {marker.decode()}")


if __name__ == "__main__":
    if len(sys.argv) not in (3, 4) or (len(sys.argv) == 4 and sys.argv[3] != "--full"):
        raise SystemExit(f"Usage: {sys.argv[0]} libAllPlayView.so allplay-rootd [--full]")
    check(Path(sys.argv[1]), Path(sys.argv[2]), "--full" in sys.argv[3:])
