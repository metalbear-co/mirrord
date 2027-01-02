"""
Check files on Windows the way `java.io.File` does, without opening them.
"""

import ctypes
import os
from ctypes import wintypes

FILE_ATTRIBUTE_NORMAL = 0x80
INVALID_FILE_ATTRIBUTES = 0xFFFFFFFF
GET_FILE_EX_INFO_STANDARD = 0


class FileAttributeData(ctypes.Structure):
    _fields_ = [
        ("attributes", wintypes.DWORD),
        ("creation_time", wintypes.FILETIME),
        ("access_time", wintypes.FILETIME),
        ("write_time", wintypes.FILETIME),
        ("size_high", wintypes.DWORD),
        ("size_low", wintypes.DWORD),
    ]


kernel32 = ctypes.WinDLL("kernel32")  # ty: ignore[missing-attribute]
kernel32.GetFileAttributesW.argtypes = [wintypes.LPCWSTR]
kernel32.GetFileAttributesW.restype = wintypes.DWORD
kernel32.GetFileAttributesExW.argtypes = [
    wintypes.LPCWSTR,
    ctypes.c_int,
    ctypes.POINTER(FileAttributeData),
]
kernel32.GetFileAttributesExW.restype = wintypes.BOOL


def main():
    data = FileAttributeData()

    assert kernel32.GetFileAttributesW("/app/file") == FILE_ATTRIBUTE_NORMAL
    assert kernel32.GetFileAttributesExW("/app/file", GET_FILE_EX_INFO_STANDARD, ctypes.byref(data))
    assert data.attributes == FILE_ATTRIBUTE_NORMAL
    assert (data.size_high, data.size_low) == (1, 5)

    # Neither the remote nor this machine has the file.
    assert kernel32.GetFileAttributesW("/app/missing") == INVALID_FILE_ATTRIBUTES

    # The remote doesn't have this file, but this machine does.
    local_file = os.environ["LOCAL_FILE"]
    assert kernel32.GetFileAttributesW(local_file) != INVALID_FILE_ATTRIBUTES
    assert kernel32.GetFileAttributesExW(local_file, GET_FILE_EX_INFO_STANDARD, ctypes.byref(data))
    assert (data.size_high, data.size_low) == (0, len(b"local"))

    # A remote directory is not reported, and this machine doesn't have it.
    assert kernel32.GetFileAttributesW("/app/dir") == INVALID_FILE_ATTRIBUTES


if __name__ == "__main__":
    main()
