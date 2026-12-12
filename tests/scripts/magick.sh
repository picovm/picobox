# ImageMagick draws, resizes, and converts an image, then describes it.
# PPM, not PNG: ImageMagick stamps a PNG with the time it wrote it.
cd /tmp
convert -size 120x80 gradient:red-blue -fill white -draw 'circle 60,40 60,10' a.png
convert a.png -resize 50% -rotate 90 b.jpg
identify -format '%m %wx%h\n' a.png b.jpg
convert b.jpg -resize 10x15! ppm:- | md5sum | cut -c1-32
