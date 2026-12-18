import os, sys
root = r"F:\dev\scratch\hunt-b-files"
os.makedirs(root, exist_ok=True)
def mk(p, data=b""):
    os.makedirs(os.path.dirname(p), exist_ok=True)
    with open(p, "wb") as f:
        f.write(data)
os.makedirs(os.path.join(root, "empty"), exist_ok=True)
# 10k children
big = os.path.join(root, "tenk")
os.makedirs(big, exist_ok=True)
for i in range(10000):
    p = os.path.join(big, f"f{i:05}.txt")
    if not os.path.exists(p):
        mk(p, b"x" * (i % 7))
# zero-byte files only
for i in range(5):
    mk(os.path.join(root, "zeros", f"z{i}.log"))
# odd names
odd = os.path.join(root, "odd")
for n in ["quote's.txt", "amp & co.txt", "percent %41%2e%2e.txt", "uni-\u00e9\u00e8-\u4e2d\u6587-\U0001F600.txt", "semi;colon.txt",
          "hash#tag.txt", "trail space .txt", "brackets [1] {2}.txt", "plus+sign.txt", "back`tick.txt", "dollar $HOME.txt",
          "a" * 200 + ".txt", ".hidden-dot", "noext", "CON_like.txt", "html <not allowed>".replace("<", "").replace(">", "") + ".txt"]:
    mk(os.path.join(odd, n), n.encode("utf-8", "surrogatepass") * 50)
# deep chain (long paths)
d = "\\\\?\\" + os.path.join(root, "deep")
for i in range(400):
    d = os.path.join(d, f"d{i}")
os.makedirs(d, exist_ok=True)
mk(os.path.join(d, "bottom.txt"), b"bottom" * 100)
# compressible content
mk(os.path.join(root, "comp", "a.log"), b"same line again\n" * 50000)
mk(os.path.join(root, "comp", "sub", "b.log"), b"same line again\n" * 50000)
mk(os.path.join(root, "comp", "noise.bin"), os.urandom(300000))
print("ok")
