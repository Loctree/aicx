"""Check Git blobs without writing their contents to diagnostics."""

import functools
import hashlib
import os
import re
import subprocess
import sys
import unicodedata
from urllib.parse import unquote

# Protocol version values affect parser provenance. Only the exact existing
# declarations are allowed to contain historical labels.
PROTOCOL_LINES = {
    "crates/aicx-parser/src/adapters/gemini.rs":
        "0a0ff1e1f389ca8181dc4a32794a667ef87f7cf8ab4e2fc5e7bb9af78943fdeb",
    "crates/aicx-parser/src/adapters/grok.rs":
        "35086248adadcdde3305d54306bde7142374e45d2a2c053a815003011a74e81c",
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
    "5743b09c3effde11a07b5629f4b326cfc999baf76212a809d4bf614de245283b",
    "ffdd080824484d50506b407ca0a01c373a36f390e0621c2b715ae55dce73c6ce",
    "5b09f7003e23d36b1cce61d229d515be9faa6847ff93b3f53b46b6876f096b8a",
    "5bef68aced474a928545c406b25252d62f7708ad7f52c73ece2d6e8d6360d591",
    "2096f2aaecd7cf952c31d894a6fc7e724ebae62ff440ade5534c2c41c4ce24e7",
}
HOME = re.compile(r"/(?:users|home)/([^/ \t\r\n\"'<>:?#!`,;)]+)")
UUID = re.compile(r"\b[a-f0-9]{8}-([a-f0-9]{4})-[47][a-f0-9]{3}-[89ab][a-f0-9]{3}-([a-f0-9]{12})\b")
WORDS = re.compile(r"[^\W_]+(?:-[^\W_]+)*")


# Match normalized word triples from known queries, independent of punctuation.
PHRASES = {
    "4e85c6f56dde69c5c78246fb1a670807bc86b5ddeae91a2730c727074ac57c37",
    "3efbad6fe9e33fdd4ef1cd77b7ea5dc3a64e1aede3a36d9d7d5e1dc9d4d16c62",
    "70f16a441adc95de3753739ac0ad3eceebd78dcd0163b6431d1c4a49009047dd",
    "37a7f8df906911ff13cfb6d5cee851af6484c2d8ce1486e4a780970297b0a1d1",
    "450db31922d0dd2f514fb3736fef7f52faa17d32df84b939e6eadd94c6209e47",
    "48e4da199eaf8f61869d0235c23609f010979f83aeac6ccfc1371ad7c898bb72",
    "ee6c2f0ae8219c966c8a98fcdc19face4a836e8ca9fe23910c4c99fdbbecf5c0",
    "91d434852ca6a252a06fdbd9fdcfbca898d21dda2927e861348d1e733642891d",
    "495e5aacc4f2ccc029a3608fb93b58d1084b78db105815a187bf456d664e84cc",
    "4f7aadaaf0863f5b3df2e66333bd6be6f4b8af5d2e58d6892da278267483382e",
    "2f865281f8bca151442cfb8aa0d4eca29d07a68937272cf302c57928f122fa05",
}
IP = re.compile(r"(?<![\d.])100\.(?:6[4-9]|[7-9]\d|1[01]\d|12[0-7])\.\d{1,3}\.\d{1,3}(?!\d)")
IP_OCTETS = re.compile(r"\b100(?:u8)?,\s*(6[4-9]|[7-9]\d|1[01]\d|12[0-7]),\s*(\d{1,3}),\s*(\d{1,3})\b")
RUN = re.compile(r"\b[a-z]{2,12}-\d{6}-(\d{6})-(\d{5})\b")
INTERNAL = re.compile(
    r"\b(?:w\d+-[tr]?\d+|[a-z]-p\d+-\d+|round [iv]+ / oś|lanes? [1-5](?:[-–][1-5])?\b|"
    r"(?:pre-|post-)[a-z]-\d+\b|(?:[dg]-\d+|e\.\d+):\s|area e\.\d+\b|aud-\d+\b|"
    r"pre-[bc][1-7]\b|c\d+x\s+(?:owns|rewires|convergence)|c\d+h\s+(?:intake|compact-recall)|"
    r"l\d{2}\s*\([bcd]\)|audit item \d+ / |[abcdf]-?\d+:\s+(?:the|bug|disabled|re-apply)\b|"
    r"fleet\s+cuts?|embarg[o]\b|live\s+case\b|signed:\s*(?:claude|codex|gemini)\b|"
    r"(?:operator|founder) decision 20\d\d-|thr[o]ne\b|plan [a-z]+(?:-[a-z]+)+-v\d+\b)"
    r"|(?:^|/)\.vibecrafted/embarg[o]\.toml|(?:^|/)\.aicx/aicx-problems\.md"
)


@functools.lru_cache(maxsize=16384)
def digest(value):
    return hashlib.sha256(value.encode(errors="replace")).hexdigest()


def normalize(line):
    normalized = unicodedata.normalize("NFKC", unquote(line)).casefold()
    normalized = re.sub(r"\\u([a-f0-9]{4})", lambda m: chr(int(m[1], 16)), normalized).casefold()
    return re.sub(r"[/\\]+", "/", normalized)


def flagged(line):
    normalized = normalize(line)
    if any(m[1] != "user" for m in HOME.finditer(normalized)):
        return True
    if INTERNAL.search(normalized):
        return True
    if any(m[0] != "100.64.0.1" for m in IP.finditer(normalized)):
        return True
    if any(m.groups() not in {("64", "0", "1"), ("64", "0", "0"), ("127", "255", "255")}
           for m in IP_OCTETS.finditer(normalized)):
        return True
    if any(not (m[1].startswith("0000") and m[2].startswith("0000"))
           for m in RUN.finditer(normalized)):
        return True
    # Synthetic UUIDs use a zero second group or a low-entropy fixture tail.
    if any(m[1] != "0000" and len(set(m[2])) > 6 for m in UUID.finditer(normalized)):
        return True
    if re.search(r"__[a-f0-9]{8}__20\d\d-\d\d-\d\d__[a-f0-9]{8}", normalized):
        return True
    words = WORDS.findall(normalized)
    if any(digest(" ".join(triple)) in PHRASES
           for triple in zip(words, words[1:], words[2:])):
        return True
    for word in words:
        parts = word.split("-")
        for i in range(len(parts)):
            for n in range(1, min(3, len(parts) - i) + 1):
                if digest("-".join(parts[i:i+n])) in RESTRICTED:
                    return True
    return False


def check(path, data):
    if flagged(path):
        print(f"{path}:1")
        return True
    bad = False
    for number, line in enumerate(data.decode(errors="replace").split("\n"), 1):
        if flagged(line) and digest(line) != PROTOCOL_LINES.get(path):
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
