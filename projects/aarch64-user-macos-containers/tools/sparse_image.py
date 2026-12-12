"""Write a disk image as the blocks of it that are not zero.

usage: sparse_image.py IMAGE OUTPUT

The output is b"SPARSE01", the image's size (u64), then records of an offset
(u64), a length (u32) and that many bytes, numbers little-endian. scbox
makes its empty data disk from it on the Mac, where no mke2fs is at hand,
without shipping gigabytes of zeros.
"""

import os
import struct
import sys

BLOCK = 4096
CHUNK = 1 << 20


def data_ranges(file, size):
    """The ranges that may hold data: all of it where holes are unknown."""
    if not hasattr(os, "SEEK_DATA"):
        yield 0, size
        return
    fd = file.fileno()
    offset = 0
    while offset < size:
        try:
            start = os.lseek(fd, offset, os.SEEK_DATA)
        except OSError:
            return
        end = os.lseek(fd, start, os.SEEK_HOLE)
        yield start, end
        offset = end


def main(image, output):
    size = os.path.getsize(image)
    records = []
    with open(image, "rb") as file:
        for start, end in data_ranges(file, size):
            start -= start % BLOCK
            file.seek(start)
            offset = start
            while offset < end:
                chunk = file.read(min(CHUNK, end - offset))
                if not chunk:
                    break
                for index in range(0, len(chunk), BLOCK):
                    block = chunk[index : index + BLOCK]
                    if block.count(0) == len(block):
                        continue
                    at = offset + index
                    if records and records[-1][0] + len(records[-1][1]) == at:
                        records[-1][1].extend(block)
                    else:
                        records.append((at, bytearray(block)))
                offset += len(chunk)
    with open(output, "wb") as out:
        out.write(b"SPARSE01")
        out.write(struct.pack("<Q", size))
        for at, data in records:
            out.write(struct.pack("<QI", at, len(data)))
            out.write(data)


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
