use pyo3::{exceptions::PyValueError, prelude::*, types::PyBytes};

/// RNNoise for 16-bit interleaved PCM at 48 kHz, one `noise_suppressor::NoiseSuppressor` per channel.
#[pyclass(module = "moq_wasm")]
pub struct NoiseSuppressor {
    channels: Vec<noise_suppressor::NoiseSuppressor>,
}

#[pymethods]
impl NoiseSuppressor {
    #[classattr]
    const LATENCY_SAMPLES: usize = noise_suppressor::NoiseSuppressor::LATENCY_SAMPLES;

    #[new]
    fn new(channels: usize) -> PyResult<Self> {
        if !(1..=2).contains(&channels) {
            return Err(PyValueError::new_err(format!(
                "cannot take {channels} channels: give mono or stereo PCM"
            )));
        }
        Ok(Self {
            channels: (0..channels)
                .map(|_| noise_suppressor::NoiseSuppressor::new())
                .collect(),
        })
    }

    fn process<'py>(&mut self, py: Python<'py>, pcm: &[u8]) -> PyResult<Bound<'py, PyBytes>> {
        let channels = self.channels.len();
        if !pcm.len().is_multiple_of(2 * channels) {
            return Err(PyValueError::new_err(format!(
                "{} bytes are no whole frames of {channels}-channel 16-bit PCM",
                pcm.len()
            )));
        }
        let mut planes = vec![Vec::with_capacity(pcm.len() / 2 / channels); channels];
        for (index, sample) in pcm.as_chunks::<2>().0.iter().enumerate() {
            planes[index % channels].push(f32::from(i16::from_le_bytes(*sample)) / 32_768.0);
        }
        for (suppressor, plane) in self.channels.iter_mut().zip(&mut planes) {
            suppressor.process(plane);
        }
        let mut denoised = Vec::with_capacity(pcm.len());
        for frame in 0..pcm.len() / 2 / channels {
            for plane in &planes {
                let sample = (plane[frame] * 32_768.0).clamp(-32_768.0, 32_767.0) as i16;
                denoised.extend_from_slice(&sample.to_le_bytes());
            }
        }
        Ok(PyBytes::new(py, &denoised))
    }
}
