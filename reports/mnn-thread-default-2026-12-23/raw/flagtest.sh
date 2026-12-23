#!/bin/bash
export PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
E=/root/engines/engine-0.2.15-threadfix
I=/root/real-corpus-2026-12-22/main/005-multipage.pdf
W=/root/threadfix-bench/flags; mkdir -p "$W"
run(){ tag=$1; shift; env LD_LIBRARY_PATH="$E/lib" ANYDOC_MODELS="$E/models" ANYDOC_MNN_LIB="$E/lib/libanydoc_mnn.so" PDFIUM_LIB_PATH="$E/lib/libpdfium.so" "$@" > "$W/$tag.log" 2>&1; }
for spec in "dflt:" "t1:--threads 1" "e1:--mnn-engines 1" "prootenv:"; do
 tag=${spec%%:*}; args=${spec#*:}
 if [ "$tag" = prootenv ]; then
   /usr/bin/time -f '%e %U %S %M %w' env PROOT_LOADER=/tmp/fake PROOT_TMP_DIR=/tmp LD_LIBRARY_PATH="$E/lib" ANYDOC_MODELS="$E/models" ANYDOC_MNN_LIB="$E/lib/libanydoc_mnn.so" PDFIUM_LIB_PATH="$E/lib/libpdfium.so" "$E/bin/anydoc" "$I" -o "$W/$tag.md" --engine mnn $args >"$W/$tag.log" 2>"$W/$tag.time"
 else
   /usr/bin/time -f '%e %U %S %M %w' env LD_LIBRARY_PATH="$E/lib" ANYDOC_MODELS="$E/models" ANYDOC_MNN_LIB="$E/lib/libanydoc_mnn.so" PDFIUM_LIB_PATH="$E/lib/libpdfium.so" "$E/bin/anydoc" "$I" -o "$W/$tag.md" --engine mnn $args >"$W/$tag.log" 2>"$W/$tag.time"
 fi
 printf '%s\t' "$tag"; cat "$W/$tag.time"; grep 'OCR engine' "$W/$tag.log" | head -1
done
