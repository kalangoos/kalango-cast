# Dados de teste

`fala-cc0.s16le`: 3,1 s de fala real (uma pessoa lendo em japonês: "日本語で書かれた本を読みます。"), PCM de 16 bits
little-endian, mono, 16 kHz, sem cabeçalho. É o clipe `common_voice_ja_20461197` do Mozilla Common Voice 8.0 (parte de
teste em japonês, linha 264 do espelho `japanese-asr/ja_asr.common_voice_8_0` no Hugging Face), **CC0 1.0** (domínio
público: pode ser copiado sem atribuição), decodificado do MP3 de 48 kHz e reamostrado para 16 kHz. SHA-256 deste
arquivo: `fab4b56770d77e0510e989306deed3c0e667b10a8a4bf11f72f91c18def638ec`.

Os testes usam esta fala para conferir que o detector a ouve (e que as legendas a deixam passar); nada aqui vai para o
binário.
