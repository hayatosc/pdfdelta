use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::Result;

use super::{
    CorrespondenceScope, DocumentGraph, EvidenceLimits, EvidenceStore, GraphLimits,
    InterpretationStatus, LocalComparisonLimits, LocalViewComparison, MatchingLimits, NodeContent,
    NodeId, ProposalBasis, ScopeMatching, ScopeProposals, ValidatedGraph, VisualCandidateLimits,
    VisualCandidateSearch, compare_local_views, dependencies::candidate_dependencies,
    propose_scope_correspondences, solve_correspondence_scope, visual::append_visual_candidates,
};

#[derive(Clone, Copy)]
pub struct DocumentView<'a> {
    pub evidence: &'a EvidenceStore,
    pub graph: &'a DocumentGraph,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DocumentComparisonLimits {
    pub evidence: EvidenceLimits,
    pub graph: GraphLimits,
    pub matching: MatchingLimits,
    pub local: LocalComparisonLimits,
    pub visual: VisualCandidateLimits,
    pub text: super::TextCandidateLimits,
    pub keys: super::KeyPresenceLimits,
    pub extraction: super::ExtractionDependencyLimits,
    /// Whether another engine supplies the text channel.
    ///
    /// When true, text content is no longer a comparison obligation: local
    /// text comparisons are not computed, text-only ownership components and
    /// the retained text candidate search do not add unresolved reasons, and
    /// only the correspondences themselves are kept as relationship and
    /// structure context. Non-text proposals, comparisons, and obligations are
    /// unchanged, and components that mix text with non-text sources keep every
    /// obligation. The caller is responsible for withholding the text channel
    /// from [`MatchingChannels`](super::MatchingChannels) so text views are not
    /// also selected through a relationship request.
    pub supersede_text: bool,
}

/// Shared-evidence text positions that flow ownership replaced.
///
/// Flow supplies the text channel, so the shared search does not compute a
/// second local text comparison. These counts record the positions it skipped;
/// an empty record means no such position was recorded, not that a text search
/// completed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlowOwnedTextEvidence {
    /// Ownership components whose proposals reference only text nodes.
    pub components: usize,
    /// Local text comparisons that flow ownership replaced.
    pub comparisons: usize,
    /// Count per obligation the shared search did not evaluate.
    #[serde(default, alias = "obligations")]
    pub unchecked_obligations: BTreeMap<super::UnresolvedReason, usize>,
}

impl FlowOwnedTextEvidence {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.components == 0 && self.comparisons == 0 && self.unchecked_obligations.is_empty()
    }

    pub(crate) fn record_unchecked(&mut self, reason: super::UnresolvedReason) {
        *self.unchecked_obligations.entry(reason).or_insert(0) += 1;
    }

    pub(crate) fn add(&mut self, other: &Self) {
        self.components = self.components.saturating_add(other.components);
        self.comparisons = self.comparisons.saturating_add(other.comparisons);
        for (reason, count) in &other.unchecked_obligations {
            *self.unchecked_obligations.entry(*reason).or_insert(0) += count;
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeViewComparison {
    pub candidates: ScopeProposals,
    pub matching: ScopeMatching,
    /// Histories that weighted matching alone cannot distinguish. They do not
    /// supply absence witnesses or discharge comparison coverage.
    #[serde(default)]
    pub counterpart_decisions: super::CounterpartDecisions,
    pub visual_search: VisualCandidateSearch,
    pub text_search: super::TextCandidateSearch,
    pub comparisons: Vec<LocalViewComparison>,
    /// Mandatory candidate indexes admitted after dependency checks. Retained
    /// across hierarchy traversal for cross-scope relationship comparison.
    pub accepted_correspondences: Vec<usize>,
    /// Source-checked interior equality may support a non-owning text boundary
    /// without identifying its whole padded paragraph. These proposals never
    /// enter whole-node comparisons or relation mapping. A separately validated
    /// native domain can account for the interior without owning its padding.
    #[serde(default)]
    pub text_boundary_correspondences: Vec<usize>,
    #[serde(default)]
    pub native_text_domains: Vec<super::NativeTextDomainEquality>,
    #[serde(default)]
    pub native_text_intervals: Vec<super::NativeTextIntervalComparison>,
    /// Candidate indexes requiring a more specific child scope or group view.
    pub structural_correspondences: Vec<usize>,
    /// Conditional local results never imply that an entire PDF is complete.
    pub unresolved: Vec<String>,
    /// Classification of each retained message, aligned by index.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub obligations: Vec<super::UnresolvedObligation>,
    #[serde(default)]
    pub extraction_dependencies: Vec<super::ExtractionDependency>,
    /// Non-owning comparisons of closed intervals or inferred paragraph groups. Excluded from
    /// strict comparison iterators, coverage, and automatic change ownership.
    #[serde(default)]
    pub text_scope_reviews: Vec<super::TextScopeReview>,
    /// Text evidence another engine supplied. Present only when the shared
    /// search skipped text positions; absence is not a completed search.
    #[serde(
        default,
        alias = "superseded_text",
        skip_serializing_if = "FlowOwnedTextEvidence::is_empty"
    )]
    pub flow_owned_text: FlowOwnedTextEvidence,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_cut_search: Option<super::SourceCutSearch>,
}

#[derive(Clone, Copy, Debug)]
pub struct HierarchyLimits {
    /// Includes the root scope.
    pub max_scopes: usize,
    pub max_depth: usize,
}

impl Default for HierarchyLimits {
    fn default() -> Self {
        Self {
            max_scopes: 1024,
            max_depth: 64,
        }
    }
}

/// A child result depends on this proposal in an earlier scope result.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParentCorrespondence {
    pub scope: usize,
    pub proposal: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComparedScope {
    pub parent: Option<ParentCorrespondence>,
    pub depth: usize,
    pub interpretation: InterpretationStatus,
    pub result: ScopeViewComparison,
}

/// Flat storage keeps traversal, serialization, and destruction stack-bounded.
/// Parent references retain the premises of every local result.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DocumentViewComparison {
    pub scopes: Vec<ComparedScope>,
    pub relations: Vec<super::RelationComparison>,
    pub relation_unresolved: Vec<String>,
    /// Classification of each retained relationship message, aligned by index.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relation_obligations: Vec<super::UnresolvedObligation>,
    /// Why relationship enumeration produced no edges when both inputs proved
    /// they have no relation source. The default records no such proof.
    #[serde(
        default,
        skip_serializing_if = "super::RelationInventoryState::is_examined_or_unproven"
    )]
    pub relation_inventory: super::RelationInventoryState,
    /// Raw key-domain facts do not discharge text or semantic relationship claims.
    #[serde(default)]
    pub key_presence: Option<super::KeyPresenceComparison>,
    /// Aggregate text evidence another engine supplied. Present only when the
    /// shared search skipped text positions; absence is not a completed search.
    #[serde(
        default,
        alias = "superseded_text",
        skip_serializing_if = "FlowOwnedTextEvidence::is_empty"
    )]
    pub flow_owned_text: FlowOwnedTextEvidence,
}

impl DocumentViewComparison {
    /// Named-element membership changes under the native key contract. These
    /// own identity evidence only and do not contribute character/value masks.
    pub fn keyed_element_operations(&self) -> impl Iterator<Item = &super::KeyedElementOperation> {
        self.key_presence
            .iter()
            .flat_map(|keys| keys.scoped.iter())
            .flat_map(|scoped| &scoped.operations)
    }

    pub fn comparisons(&self) -> impl Iterator<Item = &LocalViewComparison> {
        self.scopes
            .iter()
            .flat_map(|scope| &scope.result.comparisons)
    }

    pub fn relations(&self) -> impl Iterator<Item = &super::RelationComparison> {
        self.relations.iter()
    }

    /// Unmatched evidence and channel inventories remain caller obligations.
    #[must_use]
    pub fn search_resolved(&self) -> bool {
        self.relation_unresolved.is_empty()
            && self.scopes.iter().all(|scope| {
                scope.result.unresolved.is_empty()
                    && scope.result.structural_correspondences.is_empty()
            })
    }
}

/// Descends through mandatory container correspondences using the same solver
/// at each level. Independent child scopes retain separate matching budgets.
/// Parent inference propagates to descendants; a local exact diff cannot make
/// an inferred parent correspondence certain. Unvisited scopes remain pending.
///
/// # Errors
/// Rejects invalid evidence or graphs and a zero scope budget. Local search
/// limits are reported on the affected scope without discarding its siblings.
pub fn compare_document_views(
    old: DocumentView<'_>,
    new: DocumentView<'_>,
    root: CorrespondenceScope,
    limits: DocumentComparisonLimits,
    hierarchy: HierarchyLimits,
) -> Result<DocumentViewComparison> {
    old.graph
        .validate(old.evidence, limits.evidence, limits.graph)?;
    new.graph
        .validate(new.evidence, limits.evidence, limits.graph)?;
    compare_views(old, new, root, limits, hierarchy)
}

/// Compares graphs that already carry their evidence validation proof.
///
/// # Errors
/// Rejects a zero scope budget, comparison limits that differ from the limits
/// the graphs were validated with, and malformed local inputs.
pub fn compare_validated_documents(
    old: &ValidatedGraph,
    new: &ValidatedGraph,
    root: CorrespondenceScope,
    limits: DocumentComparisonLimits,
    hierarchy: HierarchyLimits,
) -> Result<DocumentViewComparison> {
    if limits.evidence != old.evidence_limits()
        || limits.evidence != new.evidence_limits()
        || limits.graph != old.graph_limits()
        || limits.graph != new.graph_limits()
    {
        return Err(super::evidence::invalid(
            "comparison limits differ from the validated graph limits",
        ));
    }
    compare_views(old.view(), new.view(), root, limits, hierarchy)
}

fn compare_views(
    old: DocumentView<'_>,
    new: DocumentView<'_>,
    root: CorrespondenceScope,
    limits: DocumentComparisonLimits,
    hierarchy: HierarchyLimits,
) -> Result<DocumentViewComparison> {
    if hierarchy.max_scopes == 0 {
        return Err(super::evidence::invalid(
            "document comparison requires a root scope budget",
        ));
    }
    let old_nodes: BTreeMap<_, _> = old.graph.nodes.iter().map(|node| (node.id, node)).collect();
    let new_nodes: BTreeMap<_, _> = new.graph.nodes.iter().map(|node| (node.id, node)).collect();
    let mut document = DocumentViewComparison {
        relation_obligations: Vec::new(),
        flow_owned_text: FlowOwnedTextEvidence::default(),
        key_presence: Some(super::compare_document_keys(
            old.evidence,
            new.evidence,
            &[
                (
                    super::KeyDomain::PdfFieldName,
                    limits.matching.channels.forms,
                ),
                (
                    super::KeyDomain::PdfStructureId,
                    limits.matching.channels.text || limits.matching.channels.relations,
                ),
            ]
            .into_iter()
            .filter_map(|(domain, selected)| selected.then_some(domain))
            .collect(),
            limits.keys,
        )),
        relations: Vec::new(),
        relation_unresolved: Vec::new(),
        relation_inventory: super::RelationInventoryState::default(),
        scopes: vec![ComparedScope {
            parent: None,
            depth: 0,
            interpretation: InterpretationStatus::ConditionalOnCorrespondence,
            result: compare_validated_scope(old, new, root, &[], limits)?,
        }],
    };
    let mut cursor = 0;
    while cursor < document.scopes.len() {
        let pending = document.scopes[cursor]
            .result
            .structural_correspondences
            .clone();
        for index in pending {
            let parent = &document.scopes[cursor];
            let proposal = &parent.result.candidates.proposals[index];
            if proposal.old.len() != 1 || proposal.new.len() != 1 {
                continue;
            }
            let a = old_nodes[&proposal.old[0]];
            let b = new_nodes[&proposal.new[0]];
            if !matches!(
                (&a.content, &b.content),
                (NodeContent::Container, NodeContent::Container)
            ) {
                continue;
            }
            if parent.depth == hierarchy.max_depth || document.scopes.len() == hierarchy.max_scopes
            {
                document.scopes[cursor]
                    .result
                    .unresolved
                    .push("hierarchy traversal budget left child scopes unexamined".into());
                break;
            }
            let depth = parent.depth + 1;
            let interpretation = if parent.interpretation == InterpretationStatus::Inferred
                || parent.result.matching.inferred_proposals.contains(&index)
            {
                InterpretationStatus::Inferred
            } else {
                InterpretationStatus::ConditionalOnCorrespondence
            };
            let axes: Vec<_> = parent
                .result
                .accepted_correspondences
                .iter()
                .filter_map(|index| {
                    let pair = &parent.result.candidates.proposals[*index];
                    (pair.old.len() == 1
                        && pair.new.len() == 1
                        && old_nodes[&pair.old[0]].kind == super::NodeKind::Column
                        && new_nodes[&pair.new[0]].kind == super::NodeKind::Column)
                        .then(|| (pair.old[0], pair.new[0]))
                })
                .collect();
            let mut result = match compare_validated_scope(
                old,
                new,
                CorrespondenceScope {
                    old: a.id,
                    new: b.id,
                },
                &axes,
                limits,
            ) {
                Ok(result) => result,
                Err(error @ (crate::Error::LimitExceeded { .. } | crate::Error::Unresolved(_))) => {
                    document.scopes[cursor]
                        .result
                        .unresolved
                        .push(format!("child correspondence {index}: {error}"));
                    continue;
                }
                Err(error) => return Err(error),
            };
            if interpretation == InterpretationStatus::Inferred {
                for comparison in &mut result.comparisons {
                    comparison.interpretation = InterpretationStatus::Inferred;
                }
            }
            document.scopes.push(ComparedScope {
                parent: Some(ParentCorrespondence {
                    scope: cursor,
                    proposal: index,
                }),
                depth,
                interpretation,
                result,
            });
            document.scopes[cursor]
                .result
                .structural_correspondences
                .retain(|pending| *pending != index);
        }
        cursor += 1;
    }
    super::extraction_dependencies::apply(
        old,
        new,
        document.scopes.iter_mut().map(|scope| &mut scope.result),
        limits.extraction,
    );
    if limits.matching.channels.relations {
        super::relations::compare_relations(
            old,
            new,
            &mut document,
            limits.matching.max_pair_checks,
        );
    }
    super::scoped_keys::apply(old, new, &mut document, limits.keys);
    for scope in &document.scopes {
        document.flow_owned_text.add(&scope.result.flow_owned_text);
    }
    Ok(document)
}

/// Validates evidence, enumerates candidates, resolves common ownership, then
/// applies the type-specific comparison to mandatory local pairs. No supplier
/// can bypass the solver. Incomplete enumeration suppresses every component that
/// could depend on an omitted candidate. Without a bounded endpoint population,
/// the entire scope remains unresolved; independent completed components may
/// otherwise proceed. Missing visual rivals follow their evidence dependencies.
///
/// This is a scoped result, not document-wide completeness. Callers must resolve
/// child scopes, account for unmatched evidence and selected channel inventories,
/// and preserve the parent correspondence premise.
///
/// # Errors
/// Rejects invalid evidence/graphs, invalid scope references, and malformed local
/// inputs. Local resource limits are retained without discarding independent pairs.
pub fn compare_scope_views(
    old: DocumentView<'_>,
    new: DocumentView<'_>,
    scope: CorrespondenceScope,
    limits: DocumentComparisonLimits,
) -> Result<ScopeViewComparison> {
    old.graph
        .validate(old.evidence, limits.evidence, limits.graph)?;
    new.graph
        .validate(new.evidence, limits.evidence, limits.graph)?;
    let mut result = compare_validated_scope(old, new, scope, &[], limits)?;
    super::extraction_dependencies::apply(
        old,
        new,
        std::iter::once(&mut result),
        limits.extraction,
    );
    Ok(result)
}

fn compare_validated_scope(
    old: DocumentView<'_>,
    new: DocumentView<'_>,
    scope: CorrespondenceScope,
    axes: &[(NodeId, NodeId)],
    limits: DocumentComparisonLimits,
) -> Result<ScopeViewComparison> {
    let mut candidates =
        propose_scope_correspondences(old.graph, new.graph, scope, limits.matching)?;
    let source_candidates_exhaustive = candidates.exhaustive;
    let incomplete_source_nodes = candidates.incomplete_nodes.clone();
    let text_search = super::text_candidates::append_text_candidates(
        old.graph,
        new.graph,
        scope,
        &mut candidates,
        limits.matching,
        limits.text,
    )?;
    let structure_search = super::structure_candidates::append(
        old.graph,
        new.graph,
        scope,
        axes,
        &text_search.protected_correspondences,
        &mut candidates,
        limits.matching,
    )?;
    let visual_search = append_visual_candidates(
        old,
        new,
        scope,
        &mut candidates,
        limits.matching,
        limits.visual,
    )?;
    candidates.examined_pairs = candidates
        .examined_pairs
        .saturating_add(visual_search.examined_pairs)
        .saturating_add(text_search.examined_pairs);
    candidates.exhaustive &= visual_search.exhaustive && text_search.exhaustive;
    let matching = solve_correspondence_scope(
        old.graph,
        new.graph,
        scope,
        &candidates.proposals,
        limits.matching,
    )?;
    let old_nodes: BTreeMap<_, _> = old.graph.nodes.iter().map(|node| (node.id, node)).collect();
    let new_nodes: BTreeMap<_, _> = new.graph.nodes.iter().map(|node| (node.id, node)).collect();
    let is_text = |nodes: &BTreeMap<NodeId, &super::GraphNode>, id: &NodeId| {
        nodes
            .get(id)
            .is_some_and(|node| matches!(node.content, NodeContent::Text { .. }))
    };
    let proposal_is_text = |proposal: &super::CorrespondenceProposal| {
        proposal.old.iter().all(|id| is_text(&old_nodes, id))
            && proposal.new.iter().all(|id| is_text(&new_nodes, id))
    };
    let source_incomplete_is_text = !source_candidates_exhaustive
        && incomplete_source_nodes.as_ref().is_some_and(|nodes| {
            nodes.old.iter().all(|id| is_text(&old_nodes, id))
                && nodes.new.iter().all(|id| is_text(&new_nodes, id))
        });
    // Text-only ownership components are exactly the components whose
    // obligations another text engine already answers. A component that mixes
    // text with non-text sources keeps every obligation.
    let text_only_component: Vec<bool> = if limits.supersede_text {
        matching
            .components
            .iter()
            .map(|component| {
                component
                    .proposals
                    .iter()
                    .all(|index| proposal_is_text(&candidates.proposals[*index]))
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut result = ScopeViewComparison {
        obligations: Vec::new(),
        counterpart_decisions: matching.counterpart_decisions(),
        candidates,
        matching,
        visual_search,
        text_search,
        comparisons: Vec::new(),
        accepted_correspondences: Vec::new(),
        text_boundary_correspondences: Vec::new(),
        native_text_domains: Vec::new(),
        native_text_intervals: Vec::new(),
        structural_correspondences: Vec::new(),
        unresolved: Vec::new(),
        extraction_dependencies: Vec::new(),
        text_scope_reviews: Vec::new(),
        source_cut_search: None,
        flow_owned_text: FlowOwnedTextEvidence::default(),
    };
    if !source_candidates_exhaustive && incomplete_source_nodes.is_none() {
        result.retain_unresolved(
            super::UnresolvedObligation::new(
                super::UnresolvedReason::ScopeCandidateEnumerationIncomplete,
            ),
            "scope candidate enumeration is incomplete",
        );
        return Ok(result);
    }
    let pending_source = if source_candidates_exhaustive {
        Default::default()
    } else {
        if limits.supersede_text && source_incomplete_is_text {
            result
                .flow_owned_text
                .record_unchecked(super::UnresolvedReason::SourceCandidateEnumerationIncomplete);
        } else {
            result.retain_unresolved(
                super::UnresolvedObligation::new(
                    super::UnresolvedReason::SourceCandidateEnumerationIncomplete,
                ),
                "source candidate enumeration is incomplete in retained dependency regions",
            );
        }
        super::dependencies::pending_source_proposals(
            old.graph,
            new.graph,
            &result.matching,
            &result.candidates.proposals,
            incomplete_source_nodes.as_ref(),
        )
    };
    let (mut old_pending_dependencies, mut new_pending_dependencies) =
        if result.visual_search.exhaustive {
            (Default::default(), Default::default())
        } else {
            result.retain_unresolved(
                super::UnresolvedObligation::new(
                    super::UnresolvedReason::VisualCandidateEnumerationIncomplete,
                ),
                "visual candidate enumeration is incomplete",
            );
            (
                candidate_dependencies(old.graph, |node| {
                    matches!(node.content, NodeContent::Visual { .. })
                }),
                candidate_dependencies(new.graph, |node| {
                    matches!(node.content, NodeContent::Visual { .. })
                }),
            )
        };
    if !result.text_search.exhaustive {
        if limits.supersede_text {
            result
                .flow_owned_text
                .record_unchecked(super::UnresolvedReason::TextCandidateEnumerationIncomplete);
        } else {
            result.retain_unresolved(
                super::UnresolvedObligation::new(
                    super::UnresolvedReason::TextCandidateEnumerationIncomplete,
                ),
                "text candidate enumeration is incomplete",
            );
        }
        old_pending_dependencies.extend(candidate_dependencies(old.graph, |node| {
            result.text_search.old_nodes.contains(&node.id)
        }));
        new_pending_dependencies.extend(candidate_dependencies(new.graph, |node| {
            result.text_search.new_nodes.contains(&node.id)
        }));
    }
    if !structure_search.exhaustive {
        result.retain_unresolved(
            super::UnresolvedObligation::new(
                super::UnresolvedReason::StructuralCandidateEnumerationIncomplete,
            ),
            "structural candidate enumeration is incomplete",
        );
        old_pending_dependencies.extend(candidate_dependencies(old.graph, |node| {
            structure_search.old.contains(&node.id)
        }));
        new_pending_dependencies.extend(candidate_dependencies(new.graph, |node| {
            structure_search.new.contains(&node.id)
        }));
    }
    // The component scan borrows `result.matching`, so obligations are recorded
    // through the two aligned fields directly rather than through the whole
    // comparison.
    let ScopeViewComparison {
        unresolved,
        obligations,
        matching,
        candidates,
        text_search,
        text_boundary_correspondences,
        accepted_correspondences,
        structural_correspondences,
        comparisons,
        flow_owned_text,
        ..
    } = &mut result;
    flow_owned_text.components = flow_owned_text.components.saturating_add(
        text_only_component
            .iter()
            .filter(|component| **component)
            .count(),
    );
    let mut sink = super::UnresolvedSink::new(unresolved, obligations);
    for (component_index, component) in matching.components.iter().enumerate() {
        let component_is_text = limits.supersede_text
            && text_only_component
                .get(component_index)
                .copied()
                .unwrap_or(false);
        if component
            .proposals
            .iter()
            .any(|index| pending_source.contains(index))
        {
            if component_is_text {
                flow_owned_text
                    .record_unchecked(super::UnresolvedReason::ComponentDependsOnOmittedCandidates);
            } else {
                sink.retain(
                    super::UnresolvedObligation::for_component(
                        super::UnresolvedReason::ComponentDependsOnOmittedCandidates,
                        component_index,
                    ),
                    "a correspondence component depends on omitted source candidates",
                );
            }
            continue;
        }
        if !component.exhaustive {
            if component_is_text {
                flow_owned_text.record_unchecked(super::UnresolvedReason::ComponentSearchBudget);
            } else {
                sink.retain(
                    super::UnresolvedObligation::for_component(
                        super::UnresolvedReason::ComponentSearchBudget,
                        component_index,
                    ),
                    "a correspondence conflict component exceeded its search budget",
                );
            }
        } else if component.mandatory.is_empty() {
            if component_is_text {
                flow_owned_text.record_unchecked(super::UnresolvedReason::CompetingOptima);
            } else {
                sink.retain(
                    super::UnresolvedObligation::for_component(
                        super::UnresolvedReason::CompetingOptima,
                        component_index,
                    ),
                    "a correspondence conflict component has competing optima",
                );
            }
        }
        for index in &component.mandatory {
            let proposal = &candidates.proposals[*index];
            let proposal_text = limits.supersede_text && proposal_is_text(proposal);
            // Source-only mandatory matches survive every inferred supplier.
            // Other claims still depend on complete rival enumeration.
            if !text_search.protected_correspondences.contains(index)
                && (proposal
                    .old
                    .iter()
                    .any(|node| old_pending_dependencies.contains(node))
                    || proposal
                        .new
                        .iter()
                        .any(|node| new_pending_dependencies.contains(node)))
            {
                if proposal_text {
                    flow_owned_text.record_unchecked(super::UnresolvedReason::UnexaminedRivals);
                } else {
                    sink.retain(
                        super::UnresolvedObligation::for_proposal(
                            super::UnresolvedReason::UnexaminedRivals,
                            *index,
                        ),
                        format!(
                            "correspondence {index} depends on unexamined correspondence rivals"
                        ),
                    );
                }
                continue;
            }
            if proposal.basis == ProposalBasis::LiteralContentWithPadding {
                if proposal_text {
                    flow_owned_text
                        .record_unchecked(super::UnresolvedReason::UnpaddedTextBoundaryOnly);
                } else {
                    text_boundary_correspondences.push(*index);
                    sink.retain(
                        super::UnresolvedObligation::for_proposal(
                            super::UnresolvedReason::UnpaddedTextBoundaryOnly,
                            *index,
                        ),
                        format!(
                            "correspondence {index} proves only an unpadded text boundary; paragraph identity and any unaccounted sources remain unresolved"
                        ),
                    );
                }
                continue;
            }
            let a = old_nodes[&proposal.old[0]];
            let b = new_nodes[&proposal.new[0]];
            if matches!(
                (&a.content, &b.content),
                (NodeContent::Container, NodeContent::Container)
            ) {
                accepted_correspondences.push(*index);
                structural_correspondences.push(*index);
                continue;
            }
            if proposal_text {
                // The correspondence still maps relationship endpoints, but no
                // local text comparison is computed here.
                flow_owned_text.comparisons = flow_owned_text.comparisons.saturating_add(1);
                accepted_correspondences.push(*index);
                continue;
            }
            let local = if proposal.old.len() != 1 || proposal.new.len() != 1 {
                Err(crate::Error::Unresolved(
                    "native text group comparison is supplied by the flow engine".into(),
                ))
            } else {
                compare_local_views(a, b, old.evidence, new.evidence, limits.local)
            };
            match local {
                Ok(mut comparison) => {
                    if matching.inferred_proposals.contains(index) {
                        comparison.interpretation = InterpretationStatus::Inferred;
                    }
                    accepted_correspondences.push(*index);
                    comparisons.push(comparison);
                }
                Err(error @ (crate::Error::LimitExceeded { .. } | crate::Error::Unresolved(_))) => {
                    sink.retain(
                        super::UnresolvedObligation::for_proposal(
                            super::UnresolvedReason::TextComparisonLimit,
                            *index,
                        ),
                        format!("local correspondence {index}: {error}"),
                    );
                }
                Err(error) => return Err(error),
            }
        }
    }
    Ok(result)
}
