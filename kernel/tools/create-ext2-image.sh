#!/bin/bash

# Create ext2 disk image for testing
# This script creates an ext2 filesystem image that can be used for testing
# with the virtio-blk device driver in QEMU

# Configuration
IMAGE_SIZE="64M"  # 64MB image
IMAGE_NAME="ext2-test.img"
MOUNT_POINT="/tmp/ext2_mount_$$"

# Get script directory and kernel directory
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
KERNEL_DIR="$(dirname "$SCRIPT_DIR")"
IMAGE_PATH="$KERNEL_DIR/$IMAGE_NAME"

echo "Creating fresh ext2 test image: $IMAGE_PATH"

# Clean up any existing image and mount point
rm -f "$IMAGE_PATH"
mkdir -p "$MOUNT_POINT"

# Create blank image file
dd if=/dev/zero of="$IMAGE_PATH" bs=1M count=64 2>/dev/null
if [ $? -ne 0 ]; then
    echo "Error: Failed to create image file"
    exit 1
fi

# Create ext2 filesystem with 4096-byte blocks (4KB blocks for testing variable block size)
mkfs.ext2 -F -L "SCARLET" -b 4096 "$IMAGE_PATH" >/dev/null 2>&1
if [ $? -ne 0 ]; then
    echo "Error: Failed to create ext2 filesystem"
    rm -f "$IMAGE_PATH"
    exit 1
fi

# Use mtools to populate the filesystem without mounting (no sudo needed)
echo "Populating test files..."

# Create temp directory for our test files
TEMP_DIR="/tmp/ext2_staging_$$"
mkdir -p "$TEMP_DIR"
mkdir -p "$TEMP_DIR/test_files"
mkdir -p "$TEMP_DIR/empty_dir"
mkdir -p "$TEMP_DIR/documents"
mkdir -p "$TEMP_DIR/bin"

# Create various test files in staging area
echo "Hello, Scarlet!" > "$TEMP_DIR/hello.txt"
echo "This is a test file for ext2 filesystem implementation." > "$TEMP_DIR/readme.txt"

# Create a slightly larger test file
seq 1 100 > "$TEMP_DIR/test_files/numbers.txt"

# Create files with different sizes to test block allocation
echo "Small file" > "$TEMP_DIR/test_files/small.txt"

# Create 1KB file
head -c 1024 /dev/urandom | base64 > "$TEMP_DIR/test_files/1kb.txt"

# Create 4KB file (one block with 4KB block size)
head -c 4096 /dev/urandom | base64 > "$TEMP_DIR/test_files/4kb.txt"

# Create 8KB file (two blocks with 4KB block size)
head -c 8192 /dev/urandom | base64 > "$TEMP_DIR/test_files/8kb.txt"

# Create files in subdirectories
echo "Document content" > "$TEMP_DIR/documents/doc1.txt"
echo "Binary data test" > "$TEMP_DIR/bin/test_binary"

# Create a file with Japanese text for UTF-8 testing
echo "こんにちは、世界！" > "$TEMP_DIR/japanese.txt"

# First block of the sparse 5 GiB file, which is extended below
printf 'sparse start' > "$TEMP_DIR/sparse-5g.img"

# Create padding files
for i in {0..3}; do
    echo "File $i" > "$TEMP_DIR/file$i.txt"
done

# Create a simple config file
cat > "$TEMP_DIR/config.ini" << EOF
[settings]
debug=true
log_level=info
max_files=1000

[network]
enabled=true
port=8080
EOF

# Use debugfs to populate the ext2 filesystem without mounting
# Create a script for debugfs commands
DEBUGFS_SCRIPT="/tmp/debugfs_script_$$"
cat > "$DEBUGFS_SCRIPT" << EOF
cd /
mkdir test_files
mkdir empty_dir
mkdir documents
mkdir bin
write $TEMP_DIR/hello.txt hello.txt
write $TEMP_DIR/readme.txt readme.txt
write $TEMP_DIR/japanese.txt japanese.txt
write $TEMP_DIR/config.ini config.ini
write $TEMP_DIR/sparse-5g.img sparse-5g.img
bmap -a sparse-5g.img 1179648
bmap -a sparse-5g.img 1310719
sif sparse-5g.img size 5368709120
cd test_files
write $TEMP_DIR/test_files/numbers.txt numbers.txt
write $TEMP_DIR/test_files/small.txt small.txt
write $TEMP_DIR/test_files/1kb.txt 1kb.txt
write $TEMP_DIR/test_files/4kb.txt 4kb.txt
write $TEMP_DIR/test_files/8kb.txt 8kb.txt
cd /documents
write $TEMP_DIR/documents/doc1.txt doc1.txt
cd /bin
write $TEMP_DIR/bin/test_binary test_binary
cd /
EOF

# Add file creation commands
for i in {0..3}; do
    echo "write $TEMP_DIR/file$i.txt file$i.txt" >> "$DEBUGFS_SCRIPT"
done

# Populate the filesystem using debugfs
debugfs -w -f "$DEBUGFS_SCRIPT" "$IMAGE_PATH" >/dev/null 2>&1
if [ $? -ne 0 ]; then
    echo "Warning: debugfs population failed, trying alternative method..."
    # Fallback: create a simpler filesystem
    echo "Hello, Scarlet!" | debugfs -w -R "write /dev/stdin hello.txt" "$IMAGE_PATH" >/dev/null 2>&1
fi

# Fill the last blocks of the sparse 5 GiB file, so that its size needs 64 bits
# and its data past 4 GiB needs the triple indirect tree. The write command of
# debugfs 1.47.3 truncates file offsets to 32 bits, so allocate the blocks with
# bmap above and write their data straight into the image.
write_sparse_block() { # logical block, offset in the block, data
    local block
    block=$(debugfs -R "bmap sparse-5g.img $1" "$IMAGE_PATH" 2>/dev/null)
    if ! [[ "$block" =~ ^[1-9][0-9]*$ ]]; then
        echo "Error: block $1 of the sparse file was not allocated"
        exit 1
    fi
    printf '%s' "$3" | dd of="$IMAGE_PATH" bs=1 seek=$((block * 4096 + $2)) conv=notrunc 2>/dev/null
}
write_sparse_block 1179648 100 'past 4 GiB'
write_sparse_block 1310719 4086 'sparse end'

# Clean up temporary files
rm -rf "$TEMP_DIR"
rm -f "$DEBUGFS_SCRIPT"
# Clean up mount point directory
rmdir "$MOUNT_POINT" 2>/dev/null || true

echo "Fresh ext2 test image ready: $IMAGE_PATH ($(ls -lh "$IMAGE_PATH" | awk '{print $5}'))"

# Verify the image
echo "Verifying filesystem..."
timeout 10 fsck.ext2 -f -n "$IMAGE_PATH" 2>/dev/null
FSCK_RESULT=$?
if [ $FSCK_RESULT -eq 0 ]; then
    echo "Filesystem verification: OK"
elif [ $FSCK_RESULT -eq 124 ]; then
    echo "Warning: Filesystem verification timed out"
else
    echo "Warning: Filesystem verification failed"
fi

echo ""
echo "Ready for testing!"