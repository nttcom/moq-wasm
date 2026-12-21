import numpy as np
from loguru import logger

from moq_meeting_transcriber.audio import SAMPLE_RATE
from moq_meeting_transcriber.cpu_model import Transcribe

NAME = "kanaria-v1.0"
MODEL = "Parakeet-Inc/kanaria"
REVISION = "v1.0"
MODEL_DIR = "onnx/v1_0"
FILES = [f"{MODEL_DIR}/{name}" for name in ("encoder.q8.onnx", "decoder.onnx", "joiner.onnx", "tokens.txt")]

PAD = 5120
FADE = 160
PEAK = 0.95
# The model takes up to 60 s; a chunk stays under that with PAD on both ends.
MAX_CHUNK = 59 * SAMPLE_RATE
SEARCH = 10 * SAMPLE_RATE
FRAME = SAMPLE_RATE // 100
# The shortest input the model takes.
MIN_CHUNK = 9 * FRAME
BLANK = 0


def chunks(samples: np.ndarray) -> list[np.ndarray]:
    """Splits an utterance past MAX_CHUNK at the quietest 10 ms frame within SEARCH of the limit."""
    pieces = []
    start = 0
    while len(samples) - start > MAX_CHUNK:
        low = start + MAX_CHUNK - SEARCH
        high = min(start + MAX_CHUNK, len(samples) - MIN_CHUNK)
        frames = samples[low : low + (high - low) // FRAME * FRAME].reshape(-1, FRAME)
        cut = low + FRAME * int(np.argmin(np.square(frames).sum(axis=1)))
        pieces.append(samples[start:cut])
        start = cut
    pieces.append(samples[start:])
    return pieces


def prepare_audio(samples: np.ndarray) -> np.ndarray:
    fade = np.linspace(0.0, 1.0, FADE, dtype=np.float32)
    samples = samples.copy()
    samples[:FADE] *= fade
    samples[-FADE:] *= fade[::-1]
    return np.pad(samples, PAD)


def load_kanaria() -> Transcribe:
    # Imported here for the reason load_granite gives.
    import kaldi_native_fbank as knf
    import onnxruntime as ort
    from huggingface_hub import snapshot_download

    logger.info(f"loading {MODEL}")
    model_dir = f"{snapshot_download(MODEL, revision=REVISION, allow_patterns=FILES)}/{MODEL_DIR}"

    def session(name: str, threads: int) -> ort.InferenceSession:
        options = ort.SessionOptions()
        options.intra_op_num_threads = threads
        return ort.InferenceSession(f"{model_dir}/{name}", options, providers=["CPUExecutionProvider"])

    encoder = session("encoder.q8.onnx", 4)
    decoder = session("decoder.onnx", 1)
    joiner = session("joiner.onnx", 1)
    with open(f"{model_dir}/tokens.txt", encoding="utf-8") as file:
        tokens = {int(index): token for token, index in (line.rsplit(" ", 1) for line in file.read().splitlines())}
    logger.info(f"{MODEL} loaded")

    options = knf.FbankOptions()
    options.frame_opts.samp_freq = SAMPLE_RATE
    options.frame_opts.frame_length_ms = 25
    options.frame_opts.frame_shift_ms = 10
    options.frame_opts.dither = 0
    options.frame_opts.snip_edges = False
    options.frame_opts.window_type = "povey"
    options.frame_opts.preemph_coeff = 0.97
    options.mel_opts.num_bins = 80
    options.mel_opts.low_freq = 20
    options.mel_opts.high_freq = 7600

    def features(samples: np.ndarray) -> np.ndarray:
        fbank = knf.OnlineFbank(options)
        fbank.accept_waveform(SAMPLE_RATE, samples.tolist())
        fbank.input_finished()
        return np.asarray([fbank.get_frame(i) for i in range(fbank.num_frames_ready)], dtype=np.float32)

    def predict(context: tuple[int, int]) -> np.ndarray:
        return decoder.run(["decoder_out"], {"y": np.asarray([context], dtype=np.int64)})[0]

    def recognize(samples: np.ndarray) -> str:
        x = features(prepare_audio(samples))
        out, lens = encoder.run(
            ["encoder_out", "encoder_out_lens"], {"x": x[None], "x_lens": np.array([len(x)], dtype=np.int64)}
        )
        # -1 is the zero padding of the two-token context.
        context = (-1, BLANK)
        output = predict(context)
        text = []
        for frame in out[0, : int(lens[0])]:
            token = int(joiner.run(["logit"], {"encoder_out": frame[None], "decoder_out": output})[0].argmax())
            if token != BLANK:
                text.append(tokens[token])
                context = (context[1], token)
                output = predict(context)
        return "".join(text).replace("▁", " ")

    def transcribe(samples: np.ndarray) -> str:
        peak = float(np.abs(samples).max(initial=0.0))
        if peak <= np.finfo(np.float32).eps:
            return ""
        normalized = (samples * (PEAK / peak)).astype(np.float32)
        return "".join(recognize(chunk) for chunk in chunks(normalized)).strip()

    return transcribe
