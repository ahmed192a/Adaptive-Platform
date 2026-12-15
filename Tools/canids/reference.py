"""NumPy reference of the SSL CAN IDS pipeline, for checking crates/ap-canids without PyTorch.

Everything here is written from the training scripts (code/experiments/ssl_can_ids_v3.py and
ssl_can_ids_v5_road.py of the SSL repository) and from PyTorch's definitions, independently of the
Rust code:

* the paper's per-frame features (``cont_features``, with pandas) and ID tokens (``map_ids``);
* the encoder forward pass with ``nn.TransformerEncoderLayer`` semantics (post-norm, ReLU,
  LayerNorm eps 1e-5) and the pooled multi-layer embedding;
* PyTorch's default initialization, for a randomly initialized encoder (the paper's control);
* scikit-learn's LedoitWolf for the Mahalanobis scorer.

Commands:
    python3 -I reference.py fixtures DIR              parity fixtures for the Rust tests
    python3 -I reference.py demo-encoder --train CAPTURE.csv --out encoder.json [--arch micro] [--seed 0]
                                                     a randomly initialized encoder over the capture's IDs

Requires numpy, pandas and scikit-learn.
"""

import argparse
import json
import math
import os
import sys

import numpy as np
import pandas as pd
from sklearn.covariance import LedoitWolf

ARCH = {"base": dict(d=128, heads=8, ff=256, blocks=3), "tiny": dict(d=64, heads=4, ff=128, blocks=2),
        "micro": dict(d=32, heads=2, ff=64, blocks=2)}
NC, W = 11, 20


# ------------------------------------------------------------------ data, as in the training scripts
def parse_csv(path):
    """Car Hacking Dataset CSV: time, ID, DLC, data bytes..., R|T (parse_csv of ssl_can_ids_v3.py)."""
    ts, ids, dlc, data, flag = [], [], [], [], []
    with open(path) as f:
        for line in f:
            p = line.strip().split(",")
            if len(p) < 4:
                continue
            toks = p[3:]
            if toks[-1] not in ("R", "T"):
                continue
            vals = [int(v, 16) for v in toks[:-1][:8]]
            ts.append(float(p[0])); ids.append(int(p[1], 16)); dlc.append(int(p[2]))
            data.append(vals + [0] * (8 - len(vals))); flag.append(1 if toks[-1] == "T" else 0)
    return (np.array(ts), np.array(ids, np.int64), np.array(dlc, np.float64), np.array(data, np.float32),
            np.array(flag, np.int8))


def lg(x):
    return (np.clip(np.log10(x + 1e-6), -6, 1) + 6) / 7.0


def cont_features(ts, ids, dlc, data):
    order = np.argsort(ts, kind="stable"); ts, ids, dlc, data = ts[order], ids[order], dlc[order], data[order]
    dt = np.clip(np.diff(ts, prepend=ts[0]), 0, None)
    dtid = pd.DataFrame({"id": ids, "t": ts}).groupby("id")["t"].diff().to_numpy()
    dtid = np.clip(np.where(np.isnan(dtid), 10.0, dtid), 0, None)
    c = np.concatenate([(dlc / 8.0)[:, None], data / 255.0, lg(dt)[:, None], lg(dtid)[:, None]], axis=1).astype(np.float32)
    return c, ids, order


def map_ids(uniq, a):
    p = np.clip(np.searchsorted(uniq, a), 0, len(uniq) - 1)
    return np.where(uniq[p] == a, p + 2, 0).astype(np.int64)


# ------------------------------------------------------------------ PyTorch default initialization
def _linear(rs, out, inp):
    bound = 1.0 / math.sqrt(inp)                              # kaiming_uniform(a=sqrt(5)) and the bias rule
    return rs.uniform(-bound, bound, (out, inp)).astype(np.float32), rs.uniform(-bound, bound, out).astype(np.float32)


def positional(window, d):
    pe = np.zeros((window, d), np.float32)
    pos = np.arange(window, dtype=np.float32)[:, None]
    div = np.exp(np.arange(0, d, 2, dtype=np.float32) * np.float32(-math.log(10000.0) / d))
    pe[:, 0::2] = np.sin(pos * div); pe[:, 1::2] = np.cos(pos * div)
    return pe


def random_mmm(arch, vocab, window, seed):
    """State dict of a freshly constructed MMM module (same distributions as PyTorch's defaults)."""
    rs = np.random.RandomState(seed); d, ff = arch["d"], arch["ff"]; sd = {}
    sd["enc.proj.weight"], sd["enc.proj.bias"] = _linear(rs, d, NC)
    sd["enc.emb.weight"] = rs.randn(vocab, d).astype(np.float32)
    sd["enc.pe"] = positional(window, d)
    for i in range(arch["blocks"]):
        p = f"enc.layers.{i}"
        bound = math.sqrt(6.0 / (d + 3 * d))                  # xavier_uniform of in_proj_weight
        sd[f"{p}.self_attn.in_proj_weight"] = rs.uniform(-bound, bound, (3 * d, d)).astype(np.float32)
        sd[f"{p}.self_attn.in_proj_bias"] = np.zeros(3 * d, np.float32)
        w, _ = _linear(rs, d, d)
        sd[f"{p}.self_attn.out_proj.weight"], sd[f"{p}.self_attn.out_proj.bias"] = w, np.zeros(d, np.float32)
        sd[f"{p}.linear1.weight"], sd[f"{p}.linear1.bias"] = _linear(rs, ff, d)
        sd[f"{p}.linear2.weight"], sd[f"{p}.linear2.bias"] = _linear(rs, d, ff)
        for n in ("norm1", "norm2"):
            sd[f"{p}.{n}.weight"], sd[f"{p}.{n}.bias"] = np.ones(d, np.float32), np.zeros(d, np.float32)
    sd["tok"] = np.zeros(NC, np.float32)
    sd["hc.weight"], sd["hc.bias"] = _linear(rs, NC, d)
    sd["hi.weight"], sd["hi.bias"] = _linear(rs, vocab, d)
    return sd


# ------------------------------------------------------------------ forward pass, PyTorch semantics
def layer_norm(x, w, b):
    mu = x.mean(-1, keepdims=True); var = ((x - mu) ** 2).mean(-1, keepdims=True)
    return (x - mu) / np.sqrt(var + 1e-5) * w + b


def encoder_layer(sd, p, h, heads):
    """nn.TransformerEncoderLayer(norm_first=False, activation=relu) in evaluation mode."""
    B, T, d = h.shape; hd = d // heads
    qkv = h @ sd[f"{p}.self_attn.in_proj_weight"].T + sd[f"{p}.self_attn.in_proj_bias"]
    q, k, v = qkv[..., :d], qkv[..., d:2 * d], qkv[..., 2 * d:]
    split = lambda t: t.reshape(B, T, heads, hd).transpose(0, 2, 1, 3)
    q, k, v = split(q), split(k), split(v)
    s = (q / math.sqrt(hd)) @ k.transpose(0, 1, 3, 2)
    s = np.exp(s - s.max(-1, keepdims=True)); s = s / s.sum(-1, keepdims=True)
    a = (s @ v).transpose(0, 2, 1, 3).reshape(B, T, d)
    a = a @ sd[f"{p}.self_attn.out_proj.weight"].T + sd[f"{p}.self_attn.out_proj.bias"]
    h = layer_norm(h + a, sd[f"{p}.norm1.weight"], sd[f"{p}.norm1.bias"])
    f = np.maximum(h @ sd[f"{p}.linear1.weight"].T + sd[f"{p}.linear1.bias"], 0) @ sd[f"{p}.linear2.weight"].T + sd[f"{p}.linear2.bias"]
    return layer_norm(h + f, sd[f"{p}.norm2.weight"], sd[f"{p}.norm2.bias"])


def embed(sd, arch, x, ids):
    """Pooled embedding: mean over frames after the input and after every layer (float64 math)."""
    sd = {k: v.astype(np.float64) for k, v in sd.items()}
    h = x.astype(np.float64) @ sd["enc.proj.weight"].T + sd["enc.proj.bias"] + sd["enc.emb.weight"][ids] + sd["enc.pe"][: x.shape[1]]
    hs = [h.mean(1)]
    for i in range(arch["blocks"]):
        h = encoder_layer(sd, f"enc.layers.{i}", h, arch["heads"])
        hs.append(h.mean(1))
    return np.concatenate(hs, -1)


def mmm_forward(sd, arch, x, ids, mx, mi):
    """MMM.forward: masked features replaced by tok, masked IDs by token 1; feature and ID heads."""
    sd = {k: v.astype(np.float64) for k, v in sd.items()}
    xm = np.where(mx, sd["tok"][None, None, :], x); im = np.where(mi, 1, ids)
    h = xm @ sd["enc.proj.weight"].T + sd["enc.proj.bias"] + sd["enc.emb.weight"][im] + sd["enc.pe"][: x.shape[1]]
    for i in range(arch["blocks"]):
        h = encoder_layer(sd, f"enc.layers.{i}", h, arch["heads"])
    return h @ sd["hc.weight"].T + sd["hc.bias"], h @ sd["hi.weight"].T + sd["hi.bias"]


def frame_scores(sd, arch, x, ids):
    """frame_scores of ssl_can_ids_v5_road.py: masked-ID NLL and byte error (even/odd halves) per frame."""
    n, T, _ = x.shape; nll = np.zeros((n, T)); be = np.zeros((n, T))
    ev = np.zeros(NC, bool); ev[1:9:2] = True; od = np.zeros(NC, bool); od[2:9:2] = True
    for j in range(T):
        fm = np.zeros((n, T), bool); fm[:, j] = True
        _, pi = mmm_forward(sd, arch, x, ids, np.repeat(fm[:, :, None], NC, 2), fm)
        lj = pi[:, j]; m = lj.max(-1, keepdims=True); lse = (m + np.log(np.exp(lj - m).sum(-1, keepdims=True)))[:, 0]
        nll[:, j] = lse - lj[np.arange(n), ids[:, j]]
        tot = 0
        for half in (ev, od):
            mx = np.zeros((n, T, NC), bool); mx[:, j, :] = half
            pc, _ = mmm_forward(sd, arch, x, ids, mx, np.zeros((n, T), bool))
            tot = tot + ((pc[:, j] - x[:, j]) ** 2 * half).sum(-1) / half.sum()
        be[:, j] = tot / 2
    return nll, be


# ------------------------------------------------------------------ model file
def f32(v):
    """Shortest text that reads back as the same float32 (keeps the files small)."""
    return float(format(float(v), ".9g"))


def model_doc(sd, arch, can_ids, window, golden_x, golden_ids, name, description, pretrained):
    emb = embed(sd, arch, golden_x, golden_ids)
    return {
        "format": "ap-canids/1", "name": name, "pretrained": pretrained, "description": description,
        "window": window, "architecture": arch, "can_ids": [int(v) for v in can_ids],
        "tensors": {k: {"shape": list(v.shape), "data": [f32(t) for t in v.reshape(-1)]} for k, v in sd.items()},
        "golden": [{"x": [f32(t) for t in xi.reshape(-1)], "ids": [int(t) for t in ii], "embedding": [f32(t) for t in ei]}
                   for xi, ii, ei in zip(golden_x, golden_ids, emb)],
    }


def windows(c, idx, stride):
    n = (len(c) - W) // stride + 1
    starts = np.arange(n) * stride
    return np.stack([c[s:s + W] for s in starts]), np.stack([idx[s:s + W] for s in starts])


def demo_encoder(a):
    ts, ids, dlc, data, flag = parse_csv(a.train)
    if flag.any():
        sys.exit("the training capture must be attack-free")
    uniq = np.unique(ids)
    c, sids, _ = cont_features(ts, ids, dlc, data)
    X, I = windows(c, map_ids(uniq, sids), max(1, (len(c) - W) // 16))
    arch = ARCH[a.arch]
    sd = random_mmm(arch, len(uniq) + 2, W, a.seed)
    doc = model_doc(sd, arch, uniq, W, X[:16], I[:16], f"{a.arch}-untrained", a.description or
                    f"randomly initialized {a.arch} encoder (PyTorch default initialization, seed {a.seed}); "
                    "the paper's untrained-encoder control", False)
    json.dump(doc, open(a.out, "w"), separators=(",", ":"))
    print(f"wrote {a.out}: {len(uniq)} CAN IDs, {len(doc['golden'])} golden windows")


def fixtures(out):
    os.makedirs(out, exist_ok=True)
    rs = np.random.RandomState(42)
    # 1. features: an irregular capture with repeated IDs, short frames and unsorted timestamps
    n = 200
    t = np.round(np.sort(rs.uniform(0, 2, n)) + rs.choice([0, 0, 0, 0.003], n), 6)
    ids = rs.choice([0x2C0, 0x316, 0x43F, 0x18F, 0x5A0], n); dlc = rs.choice([8, 8, 8, 2, 0], n)
    data = rs.randint(0, 256, (n, 8)); data[np.arange(8)[None, :] >= dlc[:, None]] = 0
    lines = [f"{t[i]:.6f},{ids[i]:04x},{dlc[i]}" + "".join(f",{data[i, j]:02x}" for j in range(dlc[i])) + ",R" for i in range(n)]
    c, sids, order = cont_features(t, ids.astype(np.int64), dlc.astype(np.float64), data.astype(np.float32))
    uniq = np.array([0x18F, 0x2C0, 0x316])               # 0x43F and 0x5A0 are unknown
    json.dump({"capture": "\n".join(lines) + "\n", "can_ids": uniq.tolist(),
               "features": [[f32(v) for v in r] for r in c], "tokens": map_ids(uniq, sids).tolist()},
              open(f"{out}/features.json", "w"), separators=(",", ":"))
    # 2. encoder parity: a randomly initialized micro model and windows with realistic and random inputs
    arch = ARCH["micro"]; uniq27 = np.arange(0x100, 0x100 + 27); V = len(uniq27) + 2
    sd = random_mmm(arch, V, W, 7)
    gx = np.concatenate([np.repeat(c[None, :W], 1, 0), rs.rand(7, W, NC)]).astype(np.float32)
    gi = rs.randint(0, V, (8, W))
    sd["tok"] = rs.rand(NC).astype(np.float32)            # non-zero, so masking is visible
    json.dump(model_doc(sd, arch, uniq27, W, gx, gi, "micro-random", "parity fixture", False),
              open(f"{out}/reference_micro.json", "w"), separators=(",", ":"))
    nll, be = frame_scores(sd, arch, gx[:2], gi[:2])
    json.dump({"id_nll": nll.tolist(), "byte_error": be.tolist()}, open(f"{out}/context_scores.json", "w"),
              separators=(",", ":"))
    # 3. Ledoit-Wolf: correlated embeddings of random windows
    E = embed(sd, arch, rs.rand(200, W, NC).astype(np.float32), rs.randint(0, V, (200, W))).astype(np.float32)
    lw = LedoitWolf().fit(E.astype(np.float64))
    g12 = lambda a: [float(format(v, ".12g")) for v in np.asarray(a).reshape(-1)]
    json.dump({"samples": [[f32(v) for v in r] for r in E], "location": g12(lw.location_), "precision": g12(lw.precision_),
               "shrinkage": float(lw.shrinkage_), "distances": g12(lw.mahalanobis(E[:20].astype(np.float64)))},
              open(f"{out}/ledoit_wolf.json", "w"), separators=(",", ":"))
    print(f"wrote fixtures to {out} (Ledoit-Wolf shrinkage {lw.shrinkage_:.4f})")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    f = sub.add_parser("fixtures"); f.add_argument("dir")
    d = sub.add_parser("demo-encoder"); d.add_argument("--train", required=True); d.add_argument("--out", required=True)
    d.add_argument("--arch", default="micro", choices=sorted(ARCH)); d.add_argument("--seed", type=int, default=0)
    d.add_argument("--description", default="")
    a = ap.parse_args()
    fixtures(a.dir) if a.cmd == "fixtures" else demo_encoder(a)


if __name__ == "__main__":
    main()
