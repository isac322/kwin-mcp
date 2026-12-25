"""ctypes bindings of libwayland-client for a test's own data-control client."""

import ctypes
import ctypes.util


class WlInterface(ctypes.Structure):
    pass


class WlMessage(ctypes.Structure):
    _fields_ = [
        ("name", ctypes.c_char_p),
        ("signature", ctypes.c_char_p),
        ("types", ctypes.POINTER(ctypes.POINTER(WlInterface))),
    ]


WlInterface._fields_ = [
    ("name", ctypes.c_char_p),
    ("version", ctypes.c_int),
    ("method_count", ctypes.c_int),
    ("methods", ctypes.POINTER(WlMessage)),
    ("event_count", ctypes.c_int),
    ("events", ctypes.POINTER(WlMessage)),
]


class WlArgument(ctypes.Union):
    _fields_ = [
        ("i", ctypes.c_int32),
        ("u", ctypes.c_uint32),
        ("f", ctypes.c_int32),
        ("s", ctypes.c_char_p),
        ("o", ctypes.c_void_p),
        ("n", ctypes.c_uint32),
        ("a", ctypes.c_void_p),
        ("h", ctypes.c_int32),
    ]


DISPATCHER_T = ctypes.CFUNCTYPE(
    ctypes.c_int,
    ctypes.c_void_p,  # dispatcher_data
    ctypes.c_void_p,  # target wl_object* (== wl_proxy* on the client)
    ctypes.c_uint32,  # opcode
    ctypes.POINTER(WlMessage),
    ctypes.POINTER(WlArgument),
)


def _load_lib() -> ctypes.CDLL:
    candidates = []
    found = ctypes.util.find_library("wayland-client")
    if found:
        candidates.append(found)
    candidates += ["libwayland-client.so.0", "libwayland-client.so"]
    for name in candidates:
        try:
            return ctypes.CDLL(name, use_errno=True)
        except OSError:
            continue
    raise RuntimeError("libwayland-client not found")


class Wl:
    """libwayland-client function signatures (pointer-width safe)."""

    def __init__(self) -> None:
        lib = _load_lib()
        self.lib = lib
        vp = ctypes.c_void_p
        ui = ctypes.c_uint32
        ip = ctypes.POINTER(WlInterface)
        ap = ctypes.POINTER(WlArgument)

        lib.wl_display_connect.restype = vp
        lib.wl_display_connect.argtypes = [ctypes.c_char_p]
        lib.wl_display_disconnect.restype = None
        lib.wl_display_disconnect.argtypes = [vp]
        lib.wl_display_get_fd.restype = ctypes.c_int
        lib.wl_display_get_fd.argtypes = [vp]
        lib.wl_display_dispatch.restype = ctypes.c_int
        lib.wl_display_dispatch.argtypes = [vp]
        lib.wl_display_dispatch_pending.restype = ctypes.c_int
        lib.wl_display_dispatch_pending.argtypes = [vp]
        lib.wl_display_flush.restype = ctypes.c_int
        lib.wl_display_flush.argtypes = [vp]
        lib.wl_display_roundtrip.restype = ctypes.c_int
        lib.wl_display_roundtrip.argtypes = [vp]

        lib.wl_proxy_add_dispatcher.restype = ctypes.c_int
        lib.wl_proxy_add_dispatcher.argtypes = [vp, DISPATCHER_T, vp, vp]
        lib.wl_proxy_marshal_array.restype = None
        lib.wl_proxy_marshal_array.argtypes = [vp, ui, ap]
        lib.wl_proxy_marshal_array_flags.restype = vp
        lib.wl_proxy_marshal_array_flags.argtypes = [vp, ui, ip, ui, ui, ap]
        lib.wl_proxy_marshal_array_constructor_versioned.restype = vp
        lib.wl_proxy_marshal_array_constructor_versioned.argtypes = [
            vp,
            ui,
            ap,
            ip,
            ui,
        ]

        # Core interfaces generated into the library.
        self.wl_registry_interface = WlInterface.in_dll(lib, "wl_registry_interface")
        self.wl_seat_interface = WlInterface.in_dll(lib, "wl_seat_interface")


# ---------------------------------------------------------------------------
# Data-control interface tables (identical to generated protocol code)
# ---------------------------------------------------------------------------


class ProtocolTables:
    """wl_interface/wl_message definitions; kept alive for process lifetime."""

    def __init__(self, prefix: str, seat_iface: WlInterface) -> None:
        self._keep: list[object] = []
        self.manager_global = f"{prefix}_data_control_manager_v1"

        self.source = WlInterface()
        self.device = WlInterface()
        self.offer = WlInterface()
        self.manager = WlInterface()

        def types(*ifaces: WlInterface | None) -> object:
            arr = (ctypes.POINTER(WlInterface) * len(ifaces))()
            for i, f in enumerate(ifaces):
                if f is not None:
                    arr[i] = ctypes.pointer(f)
            self._keep.append(arr)
            return arr

        def msgs(spec: list[tuple[str, bytes, object]]) -> object:
            arr = (WlMessage * len(spec))()
            for i, (name, sig, ty) in enumerate(spec):
                arr[i].name = name.encode()
                arr[i].signature = sig
                arr[i].types = ty
            self._keep.append(arr)
            return arr

        self.source.name = f"{prefix}_data_control_source_v1".encode()
        self.source.version = 1
        self.source.methods = msgs(
            [
                ("offer", b"s", types(None)),
                ("destroy", b"", types()),
            ]
        )
        self.source.method_count = 2
        self.source.events = msgs(
            [
                ("send", b"sh", types(None, None)),
                ("cancelled", b"", types()),
            ]
        )
        self.source.event_count = 2

        self.device.name = f"{prefix}_data_control_device_v1".encode()
        self.device.version = 2
        self.device.methods = msgs(
            [
                ("set_selection", b"?o", types(self.source)),
                ("destroy", b"", types()),
                ("set_primary_selection", b"2?o", types(self.source)),
            ]
        )
        self.device.method_count = 3
        self.device.events = msgs(
            [
                ("data_offer", b"n", types(self.offer)),
                ("selection", b"?o", types(self.offer)),
                ("finished", b"", types()),
                ("primary_selection", b"2?o", types(self.offer)),
            ]
        )
        self.device.event_count = 4

        self.offer.name = f"{prefix}_data_control_offer_v1".encode()
        self.offer.version = 1
        self.offer.methods = msgs(
            [
                ("receive", b"sh", types(None, None)),
                ("destroy", b"", types()),
            ]
        )
        self.offer.method_count = 2
        self.offer.events = msgs([("offer", b"s", types(None))])
        self.offer.event_count = 1

        self.manager.name = self.manager_global.encode()
        self.manager.version = 2
        self.manager.methods = msgs(
            [
                ("create_data_source", b"n", types(self.source)),
                ("get_data_device", b"no", types(self.device, seat_iface)),
                ("destroy", b"", types()),
            ]
        )
        self.manager.method_count = 3
        self.manager.event_count = 0
        self.manager.events = msgs([])
