# yamnet.fp16.onnx

[YAMNet](https://github.com/tensorflow/models/tree/master/research/audioset/yamnet) (Google, Apache-2.0,
see `LICENSE`) tells 521 kinds of sound apart. `../src/music.rs` uses it to tell music from speech, and it
is compiled into `phototag-server`.

- From <https://huggingface.co/audiojs/yamnet> at `32997c946aaca3ebca95148c657838b28fe0d794`, unchanged.
- SHA-256 `0a1f3b050ebfdfa651e78fb12714c3c1fe750ceebd58529818a1ddddec515688`.
- Input `[n, 96, 64]` log-mel patches, output `[n, 521]` scores in `yamnet_class_map.csv`'s order.
