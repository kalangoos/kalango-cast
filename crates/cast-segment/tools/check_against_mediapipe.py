#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Check the converted ONNX graph against Google's own runtime for the original .tflite.

Each picture is resized to the model's resolution first, so MediaPipe's pre-processing (resize into the
input tensor) and post-processing (resize of the mask back to the picture) are the identity and both
sides see the very same input tensor. Prints the largest and mean difference of the person probability
and how many pixels change side at the 0.5 threshold.

Dev-time tool only (never shipped). Needs `mediapipe`, `onnxruntime`, `onnx`, `numpy` and `pillow`:

    python -I check_against_mediapipe.py model.tflite model.onnx picture.jpg [picture.jpg ...]
"""

import sys

import mediapipe as mp
import numpy as np
import onnx
import onnxruntime
from PIL import Image, ImageOps


def main():
    if len(sys.argv) < 4:
        sys.exit(__doc__)
    tflite_path, onnx_path, pictures = sys.argv[1], sys.argv[2], sys.argv[3:]
    _, _, height, width = (d.dim_value for d in onnx.load(onnx_path).graph.input[0].type.tensor_type.shape.dim)
    session = onnxruntime.InferenceSession(onnx_path, providers=["CPUExecutionProvider"])
    vision = mp.tasks.vision
    options = vision.ImageSegmenterOptions(
        base_options=mp.tasks.BaseOptions(model_asset_path=tflite_path),
        running_mode=vision.RunningMode.IMAGE,
        output_confidence_masks=True,
        output_category_mask=False,
    )
    worst = 0.0
    with vision.ImageSegmenter.create_from_options(options) as segmenter:
        for picture in pictures:
            image = ImageOps.exif_transpose(Image.open(picture)).convert("RGB")
            rgb = np.asarray(image.resize((width, height), Image.BILINEAR), dtype=np.uint8)
            masks = segmenter.segment(mp.Image(image_format=mp.ImageFormat.SRGB, data=np.ascontiguousarray(rgb)))
            reference = masks.confidence_masks[-1].numpy_view().reshape(height, width)
            tensor = (rgb.astype(np.float32) / 255.0).transpose(2, 0, 1)[None]
            ours = session.run(["mask"], {"input": tensor})[0].reshape(height, width)
            diff = np.abs(ours - reference)
            flipped = np.count_nonzero((ours > 0.5) != (reference > 0.5))
            worst = max(worst, float(diff.max()))
            print(
                f"{picture}: {len(masks.confidence_masks)} mask(s) from MediaPipe; max |diff| {diff.max():.2e}, "
                f"mean |diff| {diff.mean():.2e}, pixels changing side at 0.5: {flipped}/{width * height}, "
                f"person share {np.mean(reference > 0.5):.3f} (MediaPipe) vs {np.mean(ours > 0.5):.3f} (ONNX)"
            )
    print(f"worst max |diff|: {worst:.2e}")


if __name__ == "__main__":
    main()
