set -eu
d=$1
for key in tiny indexed churn repeat conflict; do
 echo "$key"; "$d/style_palette_allocations" "$key"
 for i in 1 2 3; do
 /usr/bin/time -l "$d/style_palette_benchmark" "$key" work 2>&1 | grep 'instructions retired'
 "$d/style_palette_benchmark" "$key" tail
 done
done
