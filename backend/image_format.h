#ifndef ORBIT_IMAGE_FORMAT_H
#define ORBIT_IMAGE_FORMAT_H

/* ShadowMountPlus disk images. PKG/FPKG installers are a separate format. */
const char *image_format_for_suffix(const char *suffix);
const char *image_suffix_for_format(const char *format);

#endif
