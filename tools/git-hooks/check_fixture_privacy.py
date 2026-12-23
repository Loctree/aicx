"""Check Git blobs without writing their contents to diagnostics."""

import functools
import hashlib
import os
import re
import subprocess
import sys
import unicodedata
from urllib.parse import unquote

# Exact author/contact examples and mailbox routing rules, never whole files.
AUTHOR_LINES = {
    "CONTRIBUTING.md": {
        "42c57f887578c6cca74c3b895719897ad133a3b00bf70865b2affda41dcd8132",
    },
    "tools/git-hooks/commit-msg": {
        "d89e140313acea0b8f03f14995969e12ba7d8ac22036cfb5bf34782dcafadbda",
        "9b06263d4e97f1b82dfa087361dc3db0be66ae6d201f225a6088080b445f7c9e",
        "e69653e7241f934eaeac9f29e24e5fa637b9ba7bfad4b5ff6e757e38c970c257",
        "5bb167dfa749c7bb9c92f87a30af24f4fc73f0065b9c3b2cf6b3f9fb8dbe2db4",
        "69f064b407a96efe07ab0fb4f7da705be994c55b63079143a97115064a19b972",
        "e5fd203a42dbd94a9cca64174f2a2a58db71761d636296c6e1b6cd4c014628a0",
    },
    "tools/git-hooks/prepare-commit-msg": {
        "e69653e7241f934eaeac9f29e24e5fa637b9ba7bfad4b5ff6e757e38c970c257",
        "c118f2c381657b80c0f4d2d8386eb7001fd437de9f53eeb1baef5f83998a27d8",
        "75675eefdc9ec4013a117b460106f13080cff2a4d3688b9bd5462169c9178f36",
    },
    "tools/git-hooks/commit-msg-selftest.sh": {
        "e08edc5006c99444329e2b250c819a6e913cea04701743f61465ee68594207fa",
        "48ab3f417e0cf31f718a098fbed34de2f3812c21c241a1b7ca5b99113a895a4e",
        "5ed220ae65d42d784999d4db62cea966ea775f481971056291bdf7efbf0a2710",
        "f2681ffc02262a64073369b3ac4fffbe28819eca2679743a137af8b1f56ce8b9",
    },
}

# SHA-256 of case-folded names and repository slugs. Keep the vocabulary
# out of distributed sources. Digests are identifiers, not a secrecy boundary.
RESTRICTED = {
    "527bc96e01d06a60a1157700059ea2d66906584a2f760f87c6e371a4bf5dc252",
    "5732b132b7128581224291429b23dea1bb2bfb431395a12c61cf495f018a328f",
    "97b7c71dc6b0d55cac3b0b51485774d6c85cac567e4cc1ec5db33bde25728342",
    "94faf4cd718fc709618ab2dcdd95ef087a2cc981cbc1f9a620351af1faf4f4fc",
    "6eeeecf3a0b3e1525022df94bef3ca74851b5121d1d266e34c1386df221342a7",
    "ce477072b3ae31a10ece2f6b0849d22343f7762a2598e7a943adfdff986c28ae",

    "39c967ef901a2934ebc93ccedb62843768529dbd2e1646996948926f6a589f62",
    "b0e28b52361ccc296795cdb6956329d2570dda297e556c0a1ad9bd8daf30530e",
    "cc5c6d230c11e80cb2281122a203bb17f0dd8f0e16b1a9c78ea5dccea065c6a1",
    "d6e7ce67b180d6046751049b03ebc6f27964394021ce91a5e34305efff293d1c",
    "aff1fcab0db0d2785d84bb0c585a5ab377419fbd29d4bf9af856e460c9ccc886",
    "ccbee7b860e9ea5bb9544d453e36c3186a1a6de6d9088fe785d1c0a9521ee646",
    "ea830172bc27080fb669b2d6afe79b9640f37b5abc1c0d6111e3b469d7d37e0c",
    "effc91fdc7a327c7c0c829242c4198b8eabd2f2ea717cda94864c2234bbc33d0",
    "07af5ceac316a2e12ef3aa07e894fbbf46aad76da7347a95db558ba281597cdf",
    "01a255c416a75ec17053b523a7fb0488d9b6de83d9af548c80328879ffad52a5",
    "2966e0537d35c2d6fb59231a7ef1c74bad21846c68eb318ff7fe0d31f1cbd79f",
    "ad6cb01d360e5b598e205bc5a3957910b4569b3c806e555447922b3c22338ef2",
    "28fd7eaee1781a927392e7d4f4452e3d817458e26b241b22c7dd4b72d53910a9",
    "487025f2dc0f0a8bd20ff40c309cdf09268359e62b125d2f4b06dc250c2870b8",
    "2da5cd8d9951fe48949e9dd61e64115ed3cbdcf4c4b62a64cabfae100049c1e2",
    "baf0f4a3807d19f6c7552582fb14e34e66929af7e2b7eb9a9c5267edd7cbc537",
    "71c3c19a0452f77bc2cc961ae1f494d7a3545384db934f7b79608420b8a28547",
    "50bd8b3ee477858f05f1309c7491cc5593bdb1cb8123e09f99d278ed62bd9a4a",
    "9fe4669f06595c22ae4951fea0e795fc7d8fad8d6272ba709c284e9c66245a7e",
}
HOME = re.compile(r"/(?:users|home)/([^/ \t\r\n\"'<>:?#!`,;)]+)")
UUID = re.compile(r"\b[a-f0-9]{8}-([a-f0-9]{4})-[47][a-f0-9]{3}-[89ab][a-f0-9]{3}-([a-f0-9]{12})\b")
WORDS = re.compile(r"[^\W_]+(?:-[^\W_]+)*")


@functools.lru_cache(maxsize=16384)
def digest(value):
    return hashlib.sha256(value.encode(errors="replace")).hexdigest()


def flagged(line):
    normalized = unicodedata.normalize("NFKC", unquote(line)).casefold()
    normalized = re.sub(r"\\u([a-f0-9]{4})", lambda m: chr(int(m[1], 16)), normalized).casefold()
    normalized = re.sub(r"[/\\]+", "/", normalized)
    if any(m[1] != "user" for m in HOME.finditer(normalized)):
        return True
    # Synthetic UUIDs use a zero second group or a low-entropy fixture tail.
    if any(m[1] != "0000" and len(set(m[2])) > 6 for m in UUID.finditer(normalized)):
        return True
    if re.search(r"__[a-f0-9]{8}__20\d\d-\d\d-\d\d__[a-f0-9]{8}", normalized):
        return True
    for word in WORDS.findall(normalized):
        parts = word.split("-")
        for i in range(len(parts)):
            for n in range(1, min(3, len(parts) - i) + 1):
                if digest("-".join(parts[i:i+n])) in RESTRICTED:
                    return True
    return False


def check(path, data):
    bad = False
    for number, line in enumerate(data.decode(errors="replace").split("\n"), 1):
        if flagged(line) and digest(line) not in AUTHOR_LINES.get(path, ()):
            print(f"{path}:{number}")
            bad = True
    return bad


def scan(tree):
    listing = subprocess.check_output(["git", "ls-tree", "-rz", tree])
    bad = False
    with subprocess.Popen(["git", "cat-file", "--batch"], stdin=subprocess.PIPE,
                          stdout=subprocess.PIPE) as blobs:
        for record in listing.split(b"\0"):
            if not record:
                continue
            meta, name = record.split(b"\t", 1)
            _, kind, oid = meta.split()
            if kind != b"blob":
                continue
            blobs.stdin.write(oid + b"\n")
            blobs.stdin.flush()
            size = int(blobs.stdout.readline().split()[2])
            data = blobs.stdout.read(size)
            if len(data) != size or blobs.stdout.read(1) != b"\n":
                raise ValueError
            path = os.fsdecode(name).replace("\n", r"\n").replace("\r", r"\r")
            bad |= check(path, data)
        blobs.stdin.close()
        if blobs.wait():
            raise ValueError
    return bad


if __name__ == "__main__":
    try:
        trees = sys.argv[1:] or ["HEAD"]
        if any(not re.fullmatch(r"HEAD|[a-f0-9]{40,64}", tree) for tree in trees):
            raise ValueError
        sys.exit(any(scan(tree) for tree in trees))
    except (OSError, ValueError, IndexError, subprocess.SubprocessError):
        sys.exit(2)
