# Signatures

Every byte signature the mod scans for, with its derivation. Verified against exe SHA-256
`BFE69D104A1D83CB25EEE33155D31F57321D0CDDFB6E6DEFCDC533488CA876C4` (CL 29795) unless noted.
Re-verify after a patch with:

```powershell
python -I tools\recon\sigtest.py "C:\Program Files (x86)\Steam\steamapps\common\BioShock Infinite\Binaries\Win32\BioShockInfinite.exe"
```

A signature is accepted when **every** match decodes the same absolute operand, because inlined copies are expected. It is then validated structurally before use. If all signatures fail, the code falls back to a `.data` structural scan (`names.rs` / `objects.rs`).

| Name | Pattern | Operand | Resolves to | Matches | Derivation |
|---|---|---|---|---|---|
| GNames:FNameIsValid | `8B 0A 85 C9 78 ?? 3B 0D ?? ?? ?? ?? 7D ?? A1 ?? ?? ?? ?? 83 3C 88 00` | +15 (`A1` operand) | GNames, RVA 0x13001B0 | 1 | xref site RVA 0x1FA01E: `Index>=0 && Index<Names.Num() && Names(Index)` |
| GNames:FNameInit | `A1 ?? ?? ?? ?? 8B D0 8B 3D ?? ?? ?? ?? 89 1C 8D` | +9 (`8B 3D` operand) | GNames, RVA 0x13001B0 | 1 | xref site RVA 0x264266: Names array growth in FName::Init |
| GObjects:IndexCheck | `85 C9 78 ?? 3B 0D ?? ?? ?? ?? 7D ?? A1 ?? ?? ?? ?? 8B 04 88 F7 40 08` | +13 | GObjects, RVA 0x1311D54 | 13 (inlined) | xref site RVA 0x229EA3: index bounds check + ObjectFlags test |
| GObjects:ClearSlot | `83 3D ?? ?? ?? ?? 00 75 ?? A1 ?? ?? ?? ?? 6A 01 C7 04 88 00 00 00 00` | +10 | GObjects, RVA 0x1311D54 | 20 (inlined) | xref site RVA 0x234808: `GObjObjects(Index) = NULL` |

The DLL logs the raw xref sites of both globals on every start (`xref GNames …` lines), so new signatures can be derived quickly after a patch.

## UObject::ProcessEvent (behavioural, no byte signature)
No RTTI in this exe, so `game/game_thread.rs` identifies ProcessEvent by behaviour at runtime (recon script: `tools/recon/find_processevent.py`, game must be running):

| Step | Test | Result on CL 29795 |
|---|---|---|
| 1 | MSVC `_alloca_probe` = `51 8D 4C 24 04 2B C8 1B C0 F7 D0 23 C8 8B C4 25 00 F0 FF FF` (must be unique) | 1 match, RVA 0xD90250 |
| 2 | UObject vtable (`Core.Default__Object`) slots whose function calls the probe | |
| 3 | ...and ends with `C2 0C 00` (`ret 0Ch`: thiscall, Function/Parms/Result) | |
| 4 | ...and the `Engine.Default__Actor` vtable overrides that slot with a function that calls it (AActor::ProcessEvent → Super) | exactly 1: slot 31 (+0x7C), RVA 0x27A920, body 0x2BE bytes |

Verified live 2026-12-11: the first functions seen are script events (`XPlayerInput.PlayerInput`, `PlayerController.IsLookInputIgnored`, `GameInfo.Timer`…). The game thread is the owner of the swapchain's window. Queued tasks drain once per frame after the outermost `PlayerInput` or `PlayerTick` event; the mod picks whichever is measured at 15–500 depth-0 calls/s.

## Non-signature hooks
- `IDXGISwapChain::Present` / `ResizeBuffers`: vtable slots 8 / 13 read from a throwaway D3D11 swapchain. These live in dxgi.dll, not the game exe.
