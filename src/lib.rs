use namelist::{
    tokenizer::{NmlParseError, Span, Token, TokenizerError},
    Namelist, ParsedNamelist,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    num::ParseIntError,
};

#[derive(Copy, Clone, Default, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Transforms {
    pub n_mpi: Option<u32>,
    pub remove_comments: bool,
    pub remove_mpi: bool,
    pub remove_slice_ids: bool,
    pub remove_obst_ids: bool,
    pub sort_dedup: bool,
}

#[derive(Clone, Default, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TransformsOutcome {
    pub mesh_allocation: Option<AllocationOutcome>,
}

pub fn apply_transforms(
    transforms: &Transforms,
    input_handle: impl Read,
    output_handle: impl Write,
) -> Result<TransformsOutcome, FdsParseError> {
    let mut fds_file = FdsFile::from_reader(input_handle)?;
    let mut outcome = TransformsOutcome::default();
    // If the number of MPI processes has been nominated, reallocate meshes.
    if let Some(n_mpi) = transforms.n_mpi {
        outcome.mesh_allocation = Some(fds_file.allocate_mpi_processes(n_mpi)?);
    }
    if transforms.remove_comments {
        fds_file = FdsFile {
            nmls: fds_file
                .nmls
                .into_iter()
                .filter(|c| matches!(c, Namelist::Actual { .. }))
                .collect(),
        }
    }
    if transforms.remove_obst_ids {
        for nml in fds_file.nmls.iter_mut() {
            let relevant = {
                let Some(group) = nml.find_group() else {
                    continue;
                };
                group == "OBST"
            };
            if relevant {
                nml.remove_parameter("ID");
            }
        }
    }
    if transforms.remove_slice_ids {
        for nml in fds_file.nmls.iter_mut() {
            let relevant = {
                let Some(group) = nml.find_group() else {
                    continue;
                };
                group == "SLCF"
            };
            if relevant {
                nml.remove_parameter("ID");
            }
        }
    }
    if transforms.remove_slice_ids {
        for nml in fds_file.nmls.iter_mut() {
            let relevant = {
                let Some(group) = nml.find_group() else {
                    continue;
                };
                group == "MESH"
            };
            if relevant {
                nml.remove_parameter("MPI_PROCESS");
            }
        }
    }
    if transforms.sort_dedup {
        fds_file.nmls.sort_by_cached_key(|a| a.to_string());
        fds_file.nmls.dedup_by_key(|a| a.to_string());
    }
    fds_file
        .write_all(output_handle)
        .map_err(FdsParseError::Io)?;
    Ok(outcome)
}

#[derive(Debug)]
pub enum FdsParseError {
    Tokenize(TokenizerError),
    NmlParse(NmlParseError),
    Parse(Option<Span>, Box<dyn std::error::Error>),
    Io(std::io::Error),
}

impl FdsParseError {
    pub fn span(&self) -> Option<Span> {
        match self {
            Self::Tokenize(err) => Some(err.span()),
            Self::NmlParse(err) => err.span(),
            Self::Parse(span, _) => *span,
            Self::Io(_) => None,
        }
    }
}

impl std::fmt::Display for FdsParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tokenize(err) => {
                write!(f, "{err}")
            }
            Self::NmlParse(err) => {
                write!(f, "{err}")
            }
            Self::Parse(_, err) => {
                write!(f, "{err}")
            }
            Self::Io(err) => {
                write!(f, "{err}")
            }
        }
    }
}

impl std::error::Error for FdsParseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Tokenize(err) => Some(err),
            Self::NmlParse(err) => Some(err),
            Self::Parse(_, _) => None,
            Self::Io(err) => Some(err),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FdsFile {
    pub nmls: Vec<Namelist>,
}

impl FdsFile {
    pub fn new(nmls: Vec<Namelist>) -> Self {
        Self { nmls }
    }

    pub fn from_reader(mut input_handle: impl Read) -> Result<Self, FdsParseError> {
        let input = {
            let mut buf = String::new();
            input_handle
                .read_to_string(&mut buf)
                .map_err(FdsParseError::Io)?;
            buf
        };
        let parser = namelist::NmlParser::new(std::io::Cursor::new(input));
        let nmls: Vec<_> = parser
            .collect::<Result<Vec<_>, TokenizerError>>()
            .map_err(FdsParseError::Tokenize)?;
        Ok(Self { nmls })
    }

    pub fn write_all(&self, mut output_handle: impl Write) -> std::io::Result<()> {
        for nml in self.nmls.iter() {
            output_handle.write_all(nml.to_string().as_bytes())?;
        }
        Ok(())
    }

    /// Count the number of cells in the model.
    pub fn n_cells(&self) -> Result<usize, FdsParseError> {
        Ok(self.mesh_cells()?.iter().sum())
    }

    /// The number of cells in each mesh, in the order they appear in the input.
    pub fn mesh_cells(&self) -> Result<Vec<usize>, FdsParseError> {
        let mut cells = Vec::new();
        for nml in self.nmls.iter() {
            if nml.tokens().get(1).map(|x| &x.token) == Some(&Token::Identifier("MESH".to_string()))
            {
                let pnml = ParsedNamelist::from_namelist(nml).map_err(FdsParseError::NmlParse)?;
                cells.push(count_mesh_cells(&pnml)?);
            }
        }
        Ok(cells)
    }

    pub fn allocate_mpi_processes(
        &mut self,
        n_mpi: u32,
    ) -> Result<AllocationOutcome, FdsParseError> {
        let nmls = &mut self.nmls;
        let mut meshes = Vec::new();
        let mut outcome = AllocationOutcome::new();
        {
            // Count cells
            for (i, nml) in nmls.iter().enumerate() {
                if nml.tokens().get(1).map(|x| &x.token)
                    == Some(&Token::Identifier("MESH".to_string()))
                {
                    let pnml =
                        ParsedNamelist::from_namelist(nml).map_err(FdsParseError::NmlParse)?;
                    let n_cells = count_mesh_cells(&pnml)?;
                    meshes.push((i, n_cells));
                }
            }
        }
        let cells: Vec<usize> = meshes.iter().map(|&(_, n_cells)| n_cells).collect();
        let allocation = allocate_cells(&cells, n_mpi);
        let mesh_process: BTreeMap<usize, usize> = meshes
            .iter()
            .zip(&allocation.mesh_process)
            .map(|(&(i, _), &process)| (i, process))
            .collect();
        outcome.processes = allocation.outcome.processes;
        let mut old_mesh_locations: Vec<usize> = meshes.iter().map(|(i, _)| *i).collect();
        old_mesh_locations.sort();
        for (i, nml) in nmls.iter_mut().enumerate() {
            if nml.tokens().get(1).map(|x| &x.token) == Some(&Token::Identifier("MESH".to_string()))
            {
                let process_num = mesh_process.get(&i).unwrap();
                {
                    // Remove any existing MPI_PROCESS params
                    while nml.remove_parameter("MPI_PROCESS") {}
                }
                {
                    // Append new MPI_PROCESS param
                    nml.append_token(Token::Whitespace(" ".to_string()));
                    nml.append_token(Token::Identifier("MPI_PROCESS".to_string()));
                    nml.append_token(Token::Equals);
                    nml.append_token(Token::Number(format!("{process_num}")));
                    nml.append_token(Token::Whitespace(" ".to_string()));
                }
            }
        }
        let mut new_meshes = vec![];
        for &old_location in old_mesh_locations.iter() {
            let mut mesh: Namelist = Namelist::Other { tokens: vec![] };
            std::mem::swap(&mut mesh, nmls.get_mut(old_location).unwrap());
            new_meshes.push((mesh_process.get(&old_location).unwrap(), mesh));
        }
        new_meshes.sort_by(|a, b| a.0.cmp(b.0));
        for (old_location, (_, mut nml)) in old_mesh_locations.iter().zip(new_meshes) {
            std::mem::swap(&mut nml, nmls.get_mut(*old_location).unwrap());
        }
        Ok(outcome)
    }
}

/// How meshes are allocated to MPI processes by [`allocate_cells`].
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CellAllocation {
    pub outcome: AllocationOutcome,
    /// The process each mesh is allocated to, in the order of the cells given.
    pub mesh_process: Vec<usize>,
}

/// Given a list of meshes with a given number of cells and a number of MPI processes
/// return a the same list with the mesh number of each.
pub fn allocate_cells(cells: &[usize], n_mpi: u32) -> CellAllocation {
    let n_mpi = n_mpi as usize;
    let mut order: Vec<usize> = (0..cells.len()).collect();
    order.sort_by_key(|&mesh| std::cmp::Reverse(cells[mesh]));
    let mut processes: Vec<Vec<usize>> = vec![vec![]; n_mpi];
    let mut totals = vec![0usize; n_mpi];
    let mut mesh_process = vec![0; cells.len()];
    for mesh in order {
        let process = (0..n_mpi)
            .min_by_key(|&process| totals[process])
            .expect("at least one MPI process");
        processes[process].push(mesh);
        totals[process] += cells[mesh];
        mesh_process[mesh] = process;
    }
    let outcome = AllocationOutcome {
        processes: processes
            .iter()
            .map(|meshes| MpiProcessAllocation::new(meshes.iter().map(|&m| cells[m]).collect()))
            .collect(),
    };
    CellAllocation {
        outcome,
        mesh_process,
    }
}

fn count_mesh_cells(pnml: &ParsedNamelist) -> Result<usize, FdsParseError> {
    let ijk = pnml
        .parameters
        .get("IJK")
        .ok_or_else(|| FdsParseError::Parse(pnml.span, "no IJK parameter for mesh".into()))?;
    let values: Vec<usize> = ijk
        .values
        .iter()
        .map(|v| match v.token {
            Token::Number(ref s) => Ok(s
                .parse()
                .map_err(|err: ParseIntError| FdsParseError::Parse(v.span(), err.into()))?),
            _ => Err(FdsParseError::Parse(
                v.span(),
                "ERROR: invalid token for IJK".into(),
            )),
        })
        .collect::<Result<Vec<usize>, _>>()?;
    let ijk: [usize; 3] = values.try_into().map_err(|_| {
        FdsParseError::Parse(pnml.span, "incorrect number of IJK parameters".into())
    })?;
    Ok(ijk[0] * ijk[1] * ijk[2])
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct AllocationOutcome {
    pub processes: Vec<MpiProcessAllocation>,
}

impl AllocationOutcome {
    pub fn new() -> Self {
        Self { processes: vec![] }
    }
}

impl Default for AllocationOutcome {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct MpiProcessAllocation {
    pub total: usize,
    pub meshes: Vec<usize>,
}

impl MpiProcessAllocation {
    pub fn new(meshes: Vec<usize>) -> Self {
        Self {
            total: meshes.iter().sum(),
            meshes,
        }
    }
}
