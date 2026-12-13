# Offsets (runtime-calibrated, recorded for reference)

The mod **discovers** all of these at runtime (`ue/objects.rs`, `ue/reflection.rs`) and logs them on every start. The values below were observed on CL 29795 (exe SHA-256 `BFE69D10…88CA876C4`) on 2026-12-11. They are for humans and offline tools only; the code never hardcodes them.

## Globals (RVA from exe base)
| Global | RVA | Notes |
|---|---|---|
| GNames `TArray<FNameEntry*>` | 0x13001B0 | ~63k names in game; FNameEntry string at +0x10, ANSI |
| GObjects `TArray<UObject*>` | 0x1311D54 | ~82k objects in CitC |

## UObject (only 0x28 bytes: much smaller than stock UE3)
| Field | Offset |
|---|---|
| vtable | +0x00 |
| Index | +0x04 |
| Outer | +0x14 |
| Name (FName: Index, Number) | +0x18 / +0x1C |
| Class | +0x20 |
| (ObjectArchetype?) | +0x24 |

## UField / UStruct
| Field | Offset |
|---|---|
| UField::Next | +0x28 |
| UStruct::SuperField | +0x34 |
| UStruct::Children | +0x38 |
| (property-only chains) | +0x58 / +0x5C / +0x60 (PropertyLink etc., unconfirmed) |

## UEnum
On CL 29795, read-only inspection of Engine.Actor.ECollisionType found a TArray at +0x2C
immediately after UField. Its 12 consecutive 8-byte FNames ran from COLLIDE_CustomDefault
to COLLIDE_MAX. Resolve COLLIDE_NoCollision by name at runtime. Actor.SetCollisionType
and PrimitiveComponent.SetTraceBlocking both have iNative 0. Actor.SetCollision is 262. SetCollisionType has NumParms=1 and ParmsSize=1 (no DWORD padding).

## UFunction (after UStruct)
Derived 2026-12-11 by reading `Engine.Actor.Spawn`, `SkeletalMeshComponent.SetSkeletalMesh` and `Actor.XSetLocalLocationAndMoveActor` live with ReadProcessMemory and matching each against its reflected parameters (NumParms/ParmsSize/ReturnValueOffset all matched). Used in `game/call.rs`, which re-checks NumParms/ParmsSize per function before trusting iNative.
| Field | Offset | Notes |
|---|---|---|
| FunctionFlags | +0x70 | 0x400 = FUNC_Native |
| iNative (WORD) | +0x74 | >0 = numbered native: not callable via ProcessEvent. Seen: Abs 186, Destroy 279, XSetLocalLocationAndMoveActor 267 (= stock SetLocation), XSetLocalRotationAndMoveActor 299 (= stock SetRotation), Move 266, SetBase 298, SetPhysics 3970 |
| FriendlyName (FName) | +0x78 | |
| NumParms (BYTE) | +0x81 | |
| ParmsSize (WORD) | +0x82 | |
| ReturnValueOffset (WORD) | +0x84 | 0xFFFF = none |
| Func (native pointer) | +0x8C | |

## UProperty
| Field | Offset |
|---|---|
| ArrayDim | +0x2C |
| ElementSize | +0x30 |
| PropertyFlags (low) | +0x34 |
| Offset | +0x48 |
| UBoolProperty bitmask | +0x58 |

## Gameplay fields found by reflection
| Field | Offset | Type | Notes |
|---|---|---|---|
| Actor.XPrivateLocalLocation | +0x44 | FVector | **No script-visible `Location` in Infinite.** "Local" probably means relative to a floating section (`bPhysicsIsAffectedByFloating`, `OnJoinFloatingSection`) |
| Actor.XPrivateLocalRotation | +0x50 | FRotator | Pawn pitch stays 0; view pitch is on the controller |
| Controller.Pawn | +0x1FC | ObjectProperty | |
| Pawn.CylinderComponent → CylinderComponent.CollisionHeight | +0x2E8 → +0x1C4 | float | Player half-height 130 in the CitC hub; pawn location is the cylinder centre |
| SkeletalMeshActor.SkeletalMeshComponent | +0x214 | ComponentProperty | |
| Pawn.Health | +0x2AC | FloatProperty | Stock field; the player uses XHealth below |
| XPawn: XHealth / XHealthMax / XShield / XShieldMax | (see ClassDump.txt) | float | 1600/1600 and 0/0 in the CitC hub |

Player classes in CitC: controller `XPlayerControllerSPChallenge`, pawn `XHuman > XHumanoid > XPawn > Pawn > Actor`.
Maps: main menu `XEntry_P`, Clash in the Clouds `DLCA_Master_P`.

### CL 29795 firing failure (diagnostic only)
The 2026-12-11 off-target AV (+0x771517, caller +0x77BDD3) led to the
distance test and helper +0x6ADF10. ClassDump names +0x218 Pawn.Controller,
+0x3158 KynapseHandle and +0x48 KynapseHandle.KynapsePointer. live.py
confirmed a null native pointer on the spawned controllerless XHuman only.
The helper's fallback can return 0x1A8 for that case, exactly the invalid
read recorded by the logger. No runtime code uses these addresses.
