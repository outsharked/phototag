# yamnet.fp16.onnx

[YAMNet](https://github.com/tensorflow/models/tree/master/research/audioset/yamnet) (Google, Apache-2.0,
see `LICENSE`) tells 521 kinds of sound apart. `../src/music.rs` uses it to tell music from speech, and it
is compiled into `phototag-server`.

- From <https://huggingface.co/audiojs/yamnet> at `32997c946aaca3ebca95148c657838b28fe0d794`, unchanged.
- SHA-256 `0a1f3b050ebfdfa651e78fb12714c3c1fe750ceebd58529818a1ddddec515688`.
- Input `[n, 96, 64]` log-mel patches, output `[n, 521]` scores in `yamnet_class_map.csv`'s order.

# yunet.onnx, sface.fp16.onnx

From the [OpenCV Zoo](https://github.com/opencv/opencv_zoo) (`main` on 2026-12-18). `../src/faces.rs` uses
them to find faces and to describe each as 128 numbers. Both are compiled into `phototag-server`.

- `yunet.onnx`: `face_detection_yunet_2023mar.onnx`, unchanged (MIT, see `LICENSE.yunet`).
  SHA-256 `8f2383e4dd3cfbb4553ea8718107fc0423210dc964f9f4280604804ed2552fa4`.
- `sface.fp16.onnx`: `face_recognition_sface_2021dec.onnx` (Apache-2.0, see `LICENSE.sface`; SHA-256
  `0ba9fbfa01b5270c96627c4ef784da859931e02f04419c829e83484087c34e79`), converted to fp16 with
  `onnxconverter_common.float16.convert_float_to_float16(model, keep_io_types=True)`.
  SHA-256 `d7d88e88f3916b1bdd971f57ef208c423b13830d36096582455f34a3a71ea3fc`.

`../tests/data/three-faces.jpg` is NASA's Apollo 11 crew portrait (public domain), scaled down.
