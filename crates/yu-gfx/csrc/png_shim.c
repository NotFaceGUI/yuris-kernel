// libpng safe decode shim.
//
// The Rust png_libpng module must never call libpng without a live
// setjmp(png_jmpbuf(...)) frame: libpng reports malformed/truncated input by
// longjmp, and without a jump target png_longjmp() calls abort().
//
// This shim owns the complete libpng call sequence inside one C frame so
// longjmp never unwinds across Rust frames. It preserves the exact transform
// pipeline previously used by Rust:
//   EXPAND | STRIP_16 | GRAY_TO_RGB | PACKING, plus opaque alpha for inputs
// without alpha, producing 8-bit RGBA rows byte-identical to the image crate.

#include <png.h>
#include <stddef.h>
#include <stdint.h>
#include <string.h>

typedef struct {
    char *buf;
    size_t cap;
} yu_png_err;

static void yu_png_set_err(yu_png_err *ctx, const char *msg) {
    if (ctx == NULL || ctx->buf == NULL || ctx->cap == 0) {
        return;
    }
    if (msg == NULL) {
        msg = "libpng decode failed";
    }
    size_t n = strlen(msg);
    if (n >= ctx->cap) {
        n = ctx->cap - 1;
    }
    if (n > 0) {
        memcpy(ctx->buf, msg, n);
    }
    ctx->buf[n] = '\0';
}

static void PNGAPI yu_png_error(png_structp png_ptr, png_const_charp msg) {
    yu_png_err *ctx = (yu_png_err *)png_get_error_ptr(png_ptr);
    yu_png_set_err(ctx, msg);
    /* Returning lets libpng's png_error call png_default_error -> png_longjmp,
       which jumps to the setjmp(png_jmpbuf(...)) established below. */
}

static void PNGAPI yu_png_warning(png_structp png_ptr, png_const_charp msg) {
    (void)png_ptr;
    (void)msg;
}

typedef struct {
    const unsigned char *data;
    size_t len;
    size_t pos;
} yu_png_reader;

static void PNGAPI yu_png_read(png_structp png_ptr, png_bytep out, png_size_t len) {
    yu_png_reader *r = (yu_png_reader *)png_get_io_ptr(png_ptr);
    if (r == NULL || r->pos > r->len || len > r->len - r->pos) {
        png_error(png_ptr, "read beyond end of PNG data");
        return;
    }
    if (len != 0) {
        memcpy(out, r->data + r->pos, len);
    }
    r->pos += len;
}

/*
 * Decode a PNG into caller-supplied row pointers (height rows, each
 * width * 4 bytes). Returns 0 on success, -1 on any libpng error.
 */
int yu_png_decode_into(const unsigned char *data,
                       size_t len,
                       uint32_t width,
                       uint32_t height,
                       unsigned char **rows,
                       char *errbuf,
                       size_t errcap) {
    if (errbuf != NULL && errcap != 0) {
        errbuf[0] = '\0';
    }
    if (data == NULL || rows == NULL || width == 0 || height == 0 ||
        width > 0x2000 || height > 0x2000) {
        yu_png_err early = {errbuf, errcap};
        yu_png_set_err(&early, "invalid PNG decode arguments");
        return -1;
    }

    yu_png_err err = {errbuf, errcap};
    png_structp png_ptr = png_create_read_struct(
        PNG_LIBPNG_VER_STRING, &err, yu_png_error, yu_png_warning);
    if (png_ptr == NULL) {
        if (errbuf != NULL && errcap != 0 && errbuf[0] == '\0') {
            yu_png_set_err(&err, "png_create_read_struct failed");
        }
        return -1;
    }

    png_infop info_ptr = png_create_info_struct(png_ptr);
    if (info_ptr == NULL) {
        png_destroy_read_struct(&png_ptr, NULL, NULL);
        if (errbuf != NULL && errcap != 0 && errbuf[0] == '\0') {
            yu_png_set_err(&err, "png_create_info_struct failed");
        }
        return -1;
    }

    if (setjmp(png_jmpbuf(png_ptr))) {
        png_destroy_read_struct(&png_ptr, &info_ptr, NULL);
        if (errbuf != NULL && errcap != 0 && errbuf[0] == '\0') {
            const char *fallback = "libpng decode failed";
            size_t n = strlen(fallback);
            if (n >= errcap) {
                n = errcap - 1;
            }
            memcpy(errbuf, fallback, n);
            errbuf[n] = '\0';
        }
        return -1;
    }

    yu_png_reader reader = {data, len, 0};
    png_set_read_fn(png_ptr, &reader, yu_png_read);
    png_set_user_limits(png_ptr, 0x2000, 0x2000);
    png_read_info(png_ptr, info_ptr);

    png_uint_32 actual_w = png_get_image_width(png_ptr, info_ptr);
    png_uint_32 actual_h = png_get_image_height(png_ptr, info_ptr);
    if (actual_w != width || actual_h != height) {
        png_error(png_ptr, "PNG header dimensions changed after preflight");
        return -1;
    }

    png_set_expand(png_ptr);
    png_set_strip_16(png_ptr);
    png_set_gray_to_rgb(png_ptr);
    png_set_packing(png_ptr);
    png_set_add_alpha(png_ptr, 0xffff, PNG_FILLER_AFTER);
    (void)png_set_interlace_handling(png_ptr);
    png_read_update_info(png_ptr, info_ptr);

    if (png_get_channels(png_ptr, info_ptr) != 4 ||
        png_get_rowbytes(png_ptr, info_ptr) != (size_t)width * 4) {
        png_error(png_ptr, "unexpected PNG output layout");
        return -1;
    }

    png_read_image(png_ptr, (png_bytepp)rows);
    png_read_end(png_ptr, info_ptr);
    png_destroy_read_struct(&png_ptr, &info_ptr, NULL);
    return 0;
}
